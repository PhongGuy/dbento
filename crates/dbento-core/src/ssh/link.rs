//! The SSH link: russh client sessions, one per jump host and one for the SSH server, each
//! reached through the one before, whose host keys passed Dbento's known_hosts rules, signed
//! in, from which `direct-tcpip` channels to the database are opened.

use super::known_hosts::{self, Identity, KnownFile, Verdict};
use super::prompt::SshPrompter;
use super::resolve::resolve_ungated;
use super::{HostKey, HostKeyStatus, ResolvedSsh, SshHome, SshHop, SshResolveError, auth};
use crate::paths::StatePaths;
use crate::pool::Reusable;
use crate::proxy_route::{PROXY_CONNECT_TIMEOUT, ProxyRoute};
use crate::reached::SshRoute;
use crate::secrets::SshSecrets;
use crate::session::{ConnectError, ConnectReason, io_cause, refuse_login_proxy};
use crate::workspace::{ConnectionConfig, Workspace};
use russh::client::{self, Handle, Msg};
use russh::keys::{Algorithm, HashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{ChannelOpenFailure, Disconnect, Preferred};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_MAX: usize = 3;

/// What a ProxyCommand left behind; no command runs off Unix, so there is never one there.
#[cfg(unix)]
type Report = super::proxy::ProxyReport;
#[cfg(not(unix))]
enum Report {}

/// Stops a ProxyCommand when dropped; never built off Unix.
#[cfg(unix)]
type Guard = super::proxy::ProxyGuard;
#[cfg(not(unix))]
enum Guard {}

#[cfg(not(unix))]
impl Report {
    async fn explain(&self) -> String {
        match *self {}
    }

    fn tail(&self) -> String {
        match *self {}
    }

    fn failed_by_itself(&self) -> bool {
        match *self {}
    }
}

/// Where SSH reads from: the home holding `~/.ssh`, Dbento's own known_hosts file, the
/// ssh-agent socket, if any, and the shell a ProxyCommand runs under.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SshEnv {
    home: SshHome,
    known_hosts: PathBuf,
    agent: Option<PathBuf>,
    /// The shell a ProxyCommand runs under.
    #[cfg(unix)]
    shell: PathBuf,
    /// Where an IdentityAgent `$NAME` is looked up.
    vars: EnvVars,
}

/// The variables an [`SshEnv`] sees: a marker for the live process environment (never a copy,
/// so nothing secret lands in `Debug` or a link key), or exactly the ones a test set.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum EnvVars {
    Process,
    Given(BTreeMap<String, OsString>),
}

impl SshEnv {
    /// `home` with Dbento's known_hosts at `known_hosts`, no agent, and ProxyCommands run
    /// under `/bin/sh`.
    pub fn new(home: SshHome, known_hosts: impl Into<PathBuf>) -> SshEnv {
        SshEnv {
            home,
            known_hosts: known_hosts.into(),
            agent: None,
            #[cfg(unix)]
            shell: PathBuf::from("/bin/sh"),
            vars: EnvVars::Given(BTreeMap::new()),
        }
    }

    /// A variable as this environment sees it: the process's for `from_env`, else only
    /// `with_var` values.
    pub(crate) fn var(&self, name: &str) -> Option<OsString> {
        match &self.vars {
            EnvVars::Process => std::env::var_os(name),
            EnvVars::Given(vars) => vars.get(name).cloned(),
        }
    }

    /// The same environment with `name` set to `value`, for tests; nothing else is read.
    #[doc(hidden)]
    #[must_use]
    pub fn with_var(self, name: impl Into<String>, value: impl Into<OsString>) -> SshEnv {
        let mut vars = match self.vars {
            EnvVars::Process => BTreeMap::new(),
            EnvVars::Given(vars) => vars,
        };
        vars.insert(name.into(), value.into());
        SshEnv {
            vars: EnvVars::Given(vars),
            ..self
        }
    }

    /// The same environment with the ssh-agent listening on `socket`.
    pub fn with_agent(self, socket: impl Into<PathBuf>) -> SshEnv {
        SshEnv {
            agent: Some(socket.into()),
            ..self
        }
    }

    /// The running user's home, `paths.ssh_known_hosts`, and on Unix `$SSH_AUTH_SOCK` and
    /// the user's shell; `None` without a home.
    pub fn from_env(paths: &StatePaths) -> Option<SshEnv> {
        let env = SshEnv {
            #[cfg(unix)]
            shell: super::proxy::user_shell(),
            vars: EnvVars::Process,
            ..SshEnv::new(SshHome::from_env()?, paths.ssh_known_hosts.clone())
        };
        #[cfg(unix)]
        if let Some(socket) = std::env::var_os("SSH_AUTH_SOCK").filter(|s| !s.is_empty()) {
            return Some(env.with_agent(socket));
        }
        Some(env)
    }

    /// The home whose `~/.ssh` is read.
    pub fn home(&self) -> &SshHome {
        &self.home
    }

    /// The shell a ProxyCommand runs under.
    #[cfg(unix)]
    pub(crate) fn shell(&self) -> &Path {
        &self.shell
    }

    /// The ssh-agent's socket (on Windows, its pipe), if one is set.
    pub(crate) fn agent(&self) -> Option<&Path> {
        self.agent.as_deref()
    }
}

/// Handshakes allowed at once per SSH target, so a burst of connects cannot trip the
/// server's `MaxStartups`.
const HANDSHAKES_PER_TARGET: usize = 4;

/// A slot for one handshake to `target` (`host_name:port`), shared process-wide; `None`
/// only if the semaphore were closed, which nothing does.
pub(crate) async fn handshake_permit(target: &str) -> Option<OwnedSemaphorePermit> {
    static SLOTS: OnceLock<Mutex<HashMap<String, Arc<Semaphore>>>> = OnceLock::new();
    let semaphore = {
        let mut slots = SLOTS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            slots
                .entry(target.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(HANDSHAKES_PER_TARGET))),
        )
    };
    semaphore.acquire_owned().await.ok()
}

/// A channel to the database, carried by the SSH link.
pub(crate) type SshStream = russh::ChannelStream<Msg>;

/// How a driver reaches its database: by its own socket, through a session's SSH link, or
/// through the connection's proxy.
#[derive(Clone)]
pub(crate) enum Dialer {
    Direct,
    Ssh(Arc<SshLink>),
    Proxy(Arc<ProxyRoute>),
}

/// The database host and port (Postgres's 5432 when unset) a tunnel opens its channels to.
/// A missing host fails before anything is dialled: no default would be the user's database.
pub(crate) fn tunnel_target(conn: &ConnectionConfig) -> Result<(&str, u16), ConnectError> {
    let host = conn.host().ok_or_else(|| ConnectError::SshTunnel {
        message: "the connection has no database host for the SSH server to reach; set `host`"
            .to_owned(),
    })?;
    Ok((host, conn.port().unwrap_or(5432)))
}

/// The signed-in SSH sessions of one route: the jump hosts outermost first, then the SSH
/// server the database channels open on. Dropping it disconnects each, innermost first.
pub(crate) struct SshLink {
    hops: Vec<Handle<Checker>>,
    target: Option<Handle<Checker>>,
    runtime: tokio::runtime::Handle,
    /// How long one channel open may wait for the SSH server's answer.
    channel_timeout: Duration,
    /// The servers signed in to; `None` until the target is.
    route: Option<SshRoute>,
    /// Set once a channel open stalls: the sessions on it keep it, but none join it.
    retired: AtomicBool,
    /// Stops the route's ProxyCommand once the link is gone, even if russh still holds its
    /// stream; dropped after the disconnects are sent, so a clean close ends it on EOF.
    _proxy: Option<Guard>,
}

impl SshLink {
    /// A link with no hops and no target on the current runtime, already closed.
    #[cfg(test)]
    pub(crate) fn unopened() -> SshLink {
        SshLink {
            hops: Vec::new(),
            target: None,
            runtime: tokio::runtime::Handle::current(),
            channel_timeout: Duration::from_secs(1),
            route: None,
            retired: AtomicBool::new(false),
            _proxy: None,
        }
    }

    /// Reaches the resolved SSH server through each jump host in turn. Every session passes
    /// the host-key gate and signs in within its own connect timeout before the next is
    /// dialled through it; `prompter` answers keyboard-interactive questions, its time paused.
    pub(crate) async fn open(
        conn: &ConnectionConfig,
        resolved: &ResolvedSsh,
        env: &SshEnv,
        secrets: &SshSecrets,
        prompter: Option<&SshPrompter>,
    ) -> Result<SshLink, ConnectError> {
        let route = first_route(conn, secrets)?;
        let (mut link, via) =
            SshLink::open_hops(conn, resolved, env, secrets, prompter, route.as_ref()).await?;
        let end = Endpoint::target(resolved, &via, route.as_ref());
        let budget = Budget::default();
        let login = auth::Login {
            user: &resolved.user,
            host_name: &resolved.host_name,
            port: resolved.port,
            alias: &resolved.alias,
            identity_files: &resolved.identity_files,
            identity_agent: &resolved.identity_agent,
            identities_only: resolved.identities_only,
            certificate_files: &resolved.certificate_files,
            auth: resolved.auth,
            password: secrets.password_for(resolved),
            withheld: secrets.withheld_from(resolved),
            passphrase: secrets.key_passphrase.as_ref(),
            hop_passphrase: None,
            hop: None,
            prompter,
            budget: Some(&budget),
        };
        let prev = link.hops.last().zip(via.last().map(String::as_str));
        let (handle, proxy) =
            within_budget(&end, &budget, handshake(prev, &end, &login, env, conn)).await?;
        link.target = Some(handle);
        if proxy.is_some() {
            link._proxy = proxy;
        }
        link.route = Some(SshRoute {
            hops: via,
            server: resolved.login(),
            proxy_command: route_proxy(resolved).map(str::to_owned),
        });
        Ok(link)
    }

    /// Signs in to every jump host of `resolved` in turn, leaving the target undialled, and
    /// returns the link with the logins of those hops, outermost first. `route`, the
    /// connection's proxy, carries the dial to the first server only.
    async fn open_hops(
        conn: &ConnectionConfig,
        resolved: &ResolvedSsh,
        env: &SshEnv,
        secrets: &SshSecrets,
        prompter: Option<&SshPrompter>,
        route: Option<&ProxyRoute>,
    ) -> Result<(SshLink, Vec<String>), ConnectError> {
        // Two ways to reach the first server would leave one silently ignored, so refuse both.
        if conn.proxy().is_some() && route_proxy(resolved).is_some() {
            let first = resolved.jumps.first().map_or(&resolved.alias, |h| &h.alias);
            return Err(ConnectError::SshUnsupported {
                message: format!(
                    "the connection names a proxy and ~/.ssh/config gives the first SSH server `{first}` a ProxyCommand; use one"
                ),
            });
        }
        // Built up in place, so a failure further in still disconnects the hops already open.
        let mut link = SshLink {
            hops: Vec::new(),
            target: None,
            runtime: tokio::runtime::Handle::current(),
            channel_timeout: resolved.connect_timeout,
            route: None,
            retired: AtomicBool::new(false),
            _proxy: None,
        };
        let mut via: Vec<String> = Vec::new();
        let total = resolved.jumps.len();
        for (n, hop) in resolved.jumps.iter().enumerate() {
            let end = Endpoint {
                host_name: &hop.host_name,
                port: hop.port,
                keepalive: hop.keepalive,
                connect_timeout: hop.connect_timeout,
                via: &via,
                hop: Some((n + 1, total)),
                proxy_command: hop.proxy_command.as_deref().filter(|_| n == 0),
                route_proxy: route_proxy(resolved),
                proxy: OnceLock::new(),
                route: route.filter(|_| n == 0),
                routed: OnceLock::new(),
            };
            let budget = Budget::default();
            let mut login = hop_view(hop, secrets, (n + 1, total));
            login.prompter = prompter;
            login.budget = Some(&budget);
            let prev = link.hops.last().zip(via.last().map(String::as_str));
            let (handle, proxy) =
                within_budget(&end, &budget, handshake(prev, &end, &login, env, conn)).await?;
            link.hops.push(handle);
            if proxy.is_some() {
                link._proxy = proxy;
            }
            via.push(hop.login());
        }
        Ok((link, via))
    }

    /// The runtime the SSH connection lives on, where its channels must be served.
    #[cfg(feature = "mongodb")]
    pub(crate) fn runtime(&self) -> &tokio::runtime::Handle {
        &self.runtime
    }

    /// Opens a `direct-tcpip` channel to `host`:`port`, which the SSH server resolves.
    pub(crate) async fn channel(&self, host: &str, port: u16) -> Result<SshStream, ConnectError> {
        let refused = |why: String| ConnectError::SshTunnel {
            message: format!(
                "the SSH server would not open a channel to {host}:{port} (resolved on the SSH server): {why}"
            ),
        };
        let Some(handle) = &self.target else {
            return Err(refused("the SSH link is closed".to_owned()));
        };
        // A stalled hop would otherwise surface only when keepalive gives up, minutes later,
        // so each open is bounded by the target's connect timeout; the link itself stays up.
        let open = handle.channel_open_direct_tcpip(host, u32::from(port), "127.0.0.1", 0);
        match tokio::time::timeout(self.channel_timeout, open).await {
            Ok(opened) => opened
                .map(russh::Channel::into_stream)
                .map_err(|e| refused(channel_refusal(e))),
            Err(_) => {
                // A refusal leaves the link usable; only a stall suggests the route is unwell.
                self.retired.store(true, Ordering::Relaxed);
                let secs = self.channel_timeout.as_secs();
                let hops = self.route();
                let suspect = if hops.is_empty() {
                    "the SSH server may be stalled".to_owned()
                } else {
                    format!(
                        "the SSH server or a jump host on the route (via {}) may be stalled",
                        hops.join(", ")
                    )
                };
                Err(refused(format!("no answer within {secs} s; {suspect}")))
            }
        }
    }

    /// Asks the target's server session to re-exchange keys at the next opportunity; false
    /// without a target or when the session has gone.
    pub(crate) async fn rekey_soon(&self) -> bool {
        match &self.target {
            Some(handle) => handle.rekey_soon().await.is_ok(),
            None => false,
        }
    }

    /// True once the target or any jump host session has ended, or the target never opened.
    pub(crate) fn is_closed(&self) -> bool {
        self.target.as_ref().is_none_or(Handle::is_closed)
            || self.hops.iter().any(Handle::is_closed)
    }

    /// The jump host logins, outermost first.
    pub(crate) fn route(&self) -> &[String] {
        self.route.as_ref().map_or(&[], |r| &r.hops)
    }

    /// Every server this link signed in to and any ProxyCommand; `None` until the target is
    /// signed in.
    pub(crate) fn reached(&self) -> Option<&SshRoute> {
        self.route.as_ref()
    }
}

impl Reusable for SshLink {
    fn reusable(&self) -> bool {
        !self.is_closed() && !self.retired.load(Ordering::Relaxed)
    }
}

/// A jump host's sign-in view: its password and own passphrase from the hop map by
/// `hop.login()`, the shared passphrase second, no auth pin and never the target's password.
fn hop_view<'a>(
    hop: &'a SshHop,
    secrets: &'a SshSecrets,
    place: (usize, usize),
) -> auth::Login<'a> {
    // Looked up by the login this hop dials, so a secret stored for one login reaches no other.
    let (password, hop_passphrase) = secrets.hop_secrets(&hop.login());
    auth::Login {
        user: &hop.user,
        host_name: &hop.host_name,
        port: hop.port,
        alias: &hop.alias,
        identity_files: &hop.identity_files,
        identity_agent: &hop.identity_agent,
        identities_only: hop.identities_only,
        certificate_files: &hop.certificate_files,
        auth: None,
        password,
        withheld: None,
        passphrase: secrets.key_passphrase.as_ref(),
        hop_passphrase,
        hop: Some(place),
        prompter: None,
        budget: None,
    }
}

impl Drop for SshLink {
    fn drop(&mut self) {
        // Dropping a handle alone may leave russh's session task running, so each disconnect
        // is sent from the runtime the sessions live on: the target first, as every inner
        // session rides on the hops outside it.
        let target = self.target.take();
        let hops = std::mem::take(&mut self.hops);
        if target.is_none() && hops.is_empty() {
            return;
        }
        self.runtime.spawn(async move {
            if let Some(handle) = target {
                let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
            }
            for handle in hops.into_iter().rev() {
                let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
            }
        });
    }
}

/// How long [`SshChainCheck::exchange`] waits for a reply.
const EXCHANGE_SILENCE: Duration = Duration::from_secs(10);

/// Test seam: a link opened from a hand-built resolution, which carries one request and
/// its first reply over a fresh channel at a time.
#[doc(hidden)]
pub struct SshChainCheck(SshLink);

impl std::fmt::Debug for SshChainCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SshChainCheck")
    }
}

impl SshChainCheck {
    /// Opens the link to `resolved`, through its jump hosts if it has any.
    pub async fn open(
        conn: &ConnectionConfig,
        resolved: &ResolvedSsh,
        env: &SshEnv,
        secrets: &SshSecrets,
    ) -> Result<SshChainCheck, ConnectError> {
        SshLink::open(conn, resolved, env, secrets, None)
            .await
            .map(SshChainCheck)
            .map_err(|e| e.withheld(conn))
    }

    /// [`SshChainCheck::open`] with `prompter` answering keyboard-interactive questions.
    #[doc(hidden)]
    pub async fn open_prompting(
        conn: &ConnectionConfig,
        resolved: &ResolvedSsh,
        env: &SshEnv,
        secrets: &SshSecrets,
        prompter: SshPrompter,
    ) -> Result<SshChainCheck, ConnectError> {
        SshLink::open(conn, resolved, env, secrets, Some(&prompter))
            .await
            .map(SshChainCheck)
            .map_err(|e| e.withheld(conn))
    }

    /// Opens a channel to `host`:`port` on the final session, writes `send` and returns the
    /// first bytes read (empty on EOF); 10 s of silence is an `SshTunnel` error.
    pub async fn exchange(
        &self,
        host: &str,
        port: u16,
        send: &[u8],
    ) -> Result<Vec<u8>, ConnectError> {
        let broken = |why: String| ConnectError::SshTunnel {
            message: format!("the channel to {host}:{port} failed: {why}"),
        };
        let mut stream = self.0.channel(host, port).await?;
        stream
            .write_all(send)
            .await
            .map_err(|e| broken(e.to_string()))?;
        let mut reply = vec![0; 4096];
        let read = tokio::time::timeout(EXCHANGE_SILENCE, stream.read(&mut reply))
            .await
            .map_err(|_| broken(format!("no reply within {} s", EXCHANGE_SILENCE.as_secs())))?
            .map_err(|e| broken(e.to_string()))?;
        reply.truncate(read);
        Ok(reply)
    }
}

/// Test seam: resolves `conn`'s ssh table, opens the link, opens one channel to
/// `host`:`port` and drops both.
#[doc(hidden)]
pub async fn ssh_channel_check(
    ws: &Workspace,
    conn: &ConnectionConfig,
    env: &SshEnv,
    secrets: &SshSecrets,
    host: &str,
    port: u16,
) -> Result<(), ConnectError> {
    let opened = async {
        let resolved = resolved(ws, conn, env)?;
        let link = SshLink::open(conn, &resolved, env, secrets, None).await?;
        link.channel(host, port).await.map(drop)
    };
    opened.await.map_err(|e: ConnectError| e.withheld(conn))
}

/// Walks the route outermost first and judges each server's key by the same rules as
/// `connect`, returning the first one not trusted. Jump hosts are signed in to (by agent or
/// key, never a password) to reach the next; the final SSH server is not. Never writes any file.
pub async fn probe_host_key(
    ws: &Workspace,
    conn: &ConnectionConfig,
    env: &SshEnv,
    secrets: &SshSecrets,
) -> Result<HostKeyStatus, ConnectError> {
    let resolved = resolved(ws, conn, env).map_err(|e| e.withheld(conn))?;
    // A key the gate refused comes back as its refusal error, which the probe reports as a
    // status; only a failure unrelated to the key stays an error.
    let probed = async {
        let route = first_route(conn, secrets)?;
        let (link, via) =
            SshLink::open_hops(conn, &resolved, env, secrets, None, route.as_ref()).await?;
        let end = Endpoint::target(&resolved, &via, route.as_ref());
        let prev = link.hops.last().zip(via.last().map(String::as_str));
        // The proxy guard outlives the disconnect, so the command can end on EOF first.
        let (handle, _permit, _guard) = within_budget(
            &end,
            &Budget::default(),
            key_exchange(prev, &end, env, false),
        )
        .await?;
        let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
        Ok::<_, ConnectError>(())
    };
    match probed.await.map_err(|e| e.withheld(conn)) {
        Ok(()) => Ok(HostKeyStatus::Trusted),
        Err(ConnectError::SshHostKeyUnknown { key, .. }) => Ok(HostKeyStatus::Unknown(key)),
        Err(ConnectError::SshHostKeyChanged {
            host,
            port,
            fingerprint,
            file,
            line,
            problem,
        }) => Ok(HostKeyStatus::Changed {
            host,
            port,
            fingerprint,
            file,
            line,
            problem,
        }),
        Err(e) => Err(e),
    }
}

/// One SSH server on the route: where it is, how long it may take, and the logins of the
/// jump hosts already signed in on the way to it.
struct Endpoint<'a> {
    host_name: &'a str,
    port: u16,
    keepalive: bool,
    connect_timeout: Duration,
    via: &'a [String],
    /// `(N, M)` for "jump host N of M"; `None` for the target.
    hop: Option<(usize, usize)>,
    /// The command to dial this server through, honoured only when it is dialled first.
    proxy_command: Option<&'a str>,
    /// The command that dials the route's first server, named on every host key met on it.
    route_proxy: Option<&'a str>,
    /// The running command's report, once the dial has started it.
    proxy: OnceLock<Arc<Report>>,
    /// The connection's proxy, kept only on the first server dialled.
    route: Option<&'a ProxyRoute>,
    /// Set once the proxy has opened the tunnel to this server.
    routed: OnceLock<()>,
}

/// The ProxyCommand of the first server `resolved` dials: its first jump host, else itself.
fn route_proxy(resolved: &ResolvedSsh) -> Option<&str> {
    resolved
        .jumps
        .first()
        .map_or(resolved.proxy_command.as_deref(), |h| {
            h.proxy_command.as_deref()
        })
}

/// The proxy `conn` names, which carries the TCP dial to the first SSH server of its route. Every
/// way to that server passes here, so a login in the proxy's host is refused before a lookup.
fn first_route(
    conn: &ConnectionConfig,
    secrets: &SshSecrets,
) -> Result<Option<ProxyRoute>, ConnectError> {
    refuse_login_proxy(conn)?;
    Ok(conn
        .proxy()
        .map(|p| ProxyRoute::from_config(p, secrets.proxy_password.clone())))
}

impl<'a> Endpoint<'a> {
    /// The resolved SSH server itself, reached through `via`.
    fn target(
        resolved: &'a ResolvedSsh,
        via: &'a [String],
        route: Option<&'a ProxyRoute>,
    ) -> Endpoint<'a> {
        Endpoint {
            host_name: &resolved.host_name,
            port: resolved.port,
            keepalive: resolved.keepalive,
            connect_timeout: resolved.connect_timeout,
            via,
            hop: None,
            proxy_command: resolved
                .proxy_command
                .as_deref()
                .filter(|_| resolved.jumps.is_empty()),
            route_proxy: route_proxy(resolved),
            proxy: OnceLock::new(),
            route: route.filter(|_| resolved.jumps.is_empty()),
            routed: OnceLock::new(),
        }
    }

    /// `host_name:port`.
    fn address(&self) -> String {
        format!("{}:{}", self.host_name, self.port)
    }

    /// A failure to reach this server, marked with its place on the route for a jump host.
    fn unreachable(&self, why: String, cause: ConnectReason) -> ConnectError {
        let message = match self.hop {
            Some((n, m)) => format!("{why} (jump host {n} of {m})"),
            None => why,
        };
        ConnectError::SshConnect {
            address: self.address(),
            message,
            cause,
        }
    }

    /// A failure of the proxy at `proxy` to reach this server, named with its place on the route.
    fn proxy_unreachable(&self, proxy: String, why: &str, cause: ConnectReason) -> ConnectError {
        let place = match self.hop {
            Some((n, m)) => format!(" (jump host {n} of {m})"),
            None => String::new(),
        };
        ConnectError::ProxyConnect {
            address: proxy,
            message: format!(
                "while dialling the SSH server {}{place}: {why}",
                self.address()
            ),
            cause,
        }
    }
}

/// A connect budget that stops counting while any `Pause` lives.
#[derive(Clone, Default)]
pub(crate) struct Budget(Arc<watch::Sender<usize>>);

impl Budget {
    /// Stops the budget's clock until the returned guard drops.
    pub(crate) fn pause(&self) -> Pause {
        self.0.send_modify(|open| *open += 1);
        Pause(Arc::clone(&self.0))
    }
}

/// Holds a [`Budget`] paused; dropping it resumes the count once no other pause is open.
pub(crate) struct Pause(Arc<watch::Sender<usize>>);

impl Drop for Pause {
    fn drop(&mut self) {
        self.0.send_modify(|open| *open -= 1);
    }
}

/// `work` cut off at the server's connect timeout, which then reads as an unanswered connect.
/// Time spent while `budget` is paused (a person answering a prompt) is not counted.
async fn within_budget<T>(
    end: &Endpoint<'_>,
    budget: &Budget,
    work: impl Future<Output = Result<T, ConnectError>>,
) -> Result<T, ConnectError> {
    let mut left = end.connect_timeout;
    let mut paused = budget.0.subscribe();
    tokio::pin!(work);
    loop {
        // Counting: the work races the time left until a prompt opens.
        let started = tokio::time::Instant::now();
        tokio::select! {
            done = &mut work => return done,
            () = tokio::time::sleep(left) => {
                let late = ConnectReason::TimedOut {
                    after: end.connect_timeout,
                };
                // Until the proxy has opened the tunnel, the silence is the proxy's.
                if let (Some(route), None) = (end.route, end.routed.get()) {
                    return Err(end.proxy_unreachable(route.address(), "timed out", late));
                }
                let secs = end.connect_timeout.as_secs();
                // A proxy that started but never answered usually said why on its stderr.
                let tail = end.proxy.get().map(|report| report.tail()).unwrap_or_default();
                let why = if tail.is_empty() {
                    format!("no answer within {secs} s")
                } else {
                    format!("no answer within {secs} s; ProxyCommand stderr: {tail}")
                };
                return Err(end.unreachable(why, late));
            }
            _ = paused.wait_for(|open| *open > 0) => left = left.saturating_sub(started.elapsed()),
        }
        // Paused: only the work runs, until every prompt has closed.
        tokio::select! {
            done = &mut work => return done,
            _ = paused.wait_for(|open| *open == 0) => {}
        }
    }
}

/// `conn`'s ssh table merged with `~/.ssh/config`, its failures worded as connect errors.
pub(crate) fn resolved(
    ws: &Workspace,
    conn: &ConnectionConfig,
    env: &SshEnv,
) -> Result<ResolvedSsh, ConnectError> {
    // The kinds are told apart here, and the caller's gate then withholds their words.
    resolve_ungated(conn, ws.dir(), env.home()).map_err(|e| match e {
        SshResolveError::LoginInField { field } => ConnectError::LoginInField { field },
        SshResolveError::Unsupported { .. }
        | SshResolveError::Withheld { .. }
        | SshResolveError::Jump { .. }
        | SshResolveError::NoSsh => ConnectError::SshUnsupported {
            message: e.to_string(),
        },
        SshResolveError::Config { .. }
        | SshResolveError::OpenSsh { .. }
        | SshResolveError::BadHost { .. } => ConnectError::SshConnect {
            address: conn.ssh().map(|s| s.host().to_owned()).unwrap_or_default(),
            message: e.to_string(),
            cause: ConnectReason::SshSettings,
        },
    })
}

/// The russh client settings: keepalives when asked, and the host-key algorithms already
/// known for the server first, so it presents a key known_hosts can vouch for. With
/// `certificates`, the certificate form of each algorithm is offered too, in the same order and
/// ahead of the plain ones.
pub(crate) fn client_config(
    keepalive: bool,
    known: &[Algorithm],
    certificates: bool,
) -> client::Config {
    let default = Preferred::DEFAULT;
    let known_family = |a: &Algorithm| known.iter().any(|k| same_family(a, k));
    let key: Vec<Algorithm> = default
        .key
        .iter()
        .filter(|a| known_family(a))
        .chain(default.key.iter().filter(|a| !known_family(a)))
        .cloned()
        .collect();
    client::Config {
        keepalive_interval: keepalive.then_some(KEEPALIVE_INTERVAL),
        keepalive_max: KEEPALIVE_MAX,
        preferred: Preferred {
            host_key_certificates: if certificates {
                Cow::Owned(key.clone())
            } else {
                Cow::Borrowed(&[])
            },
            key: Cow::Owned(key),
            ..default
        },
        ..client::Config::default()
    }
}

/// Ed25519 with Ed25519, ECDSA of the same curve, and any RSA signature with any other.
fn same_family(a: &Algorithm, b: &Algorithm) -> bool {
    matches!(
        (a, b),
        (Algorithm::Ed25519, Algorithm::Ed25519) | (Algorithm::Rsa { .. }, Algorithm::Rsa { .. })
    ) || matches!((a, b), (Algorithm::Ecdsa { curve: x }, Algorithm::Ecdsa { curve: y }) if x == y)
}

/// The key exchange, then sign-in while the handshake slot is still held; returns the
/// guard of the ProxyCommand dialled for it, if any.
async fn handshake(
    prev: Option<(&Handle<Checker>, &str)>,
    end: &Endpoint<'_>,
    login: &auth::Login<'_>,
    env: &SshEnv,
    conn: &ConnectionConfig,
) -> Result<(Handle<Checker>, Option<Guard>), ConnectError> {
    let (mut handle, _permit, guard) = key_exchange(prev, end, env, true).await?;
    auth::authenticate(&mut handle, login, env, conn).await?;
    Ok((handle, guard))
}

/// The connect and the SSH key exchange under the host-key gate, returning the handshake
/// slot for sign-in to keep and the guard of a ProxyCommand it started, which stops that
/// command when dropped; a refused key fails as its host-key error. The first server is
/// dialled over TCP, or through its ProxyCommand when it has one, each later one through a
/// channel `prev`, the jump host before it, opens.
/// With `advertise`, host certificates are asked for when an `@cert-authority` line names the
/// server; the probe passes false, so it only ever sees plain keys.
async fn key_exchange(
    prev: Option<(&Handle<Checker>, &str)>,
    end: &Endpoint<'_>,
    env: &SshEnv,
    advertise: bool,
) -> Result<(Handle<Checker>, Option<OwnedSemaphorePermit>, Option<Guard>), ConnectError> {
    let address = end.address();
    let files = known_files(env).map_err(|e| end.unreachable(e, ConnectReason::Other))?;
    let id = Identity {
        host: end.host_name,
        port: end.port,
    };
    let certificates = advertise && known_hosts::cert_authority_matches(&files, &id);
    let config = Arc::new(client_config(
        end.keepalive,
        &known_hosts::known_algorithms(&files, &id),
        certificates,
    ));
    // Held from the connect to the end of sign-in, inside the caller's timeout budget.
    let permit = handshake_permit(&address).await;
    let seen = Arc::new(Mutex::new(None));
    let checker = Checker {
        host: end.host_name.to_owned(),
        port: end.port,
        files,
        certificates,
        seen: Arc::clone(&seen),
    };
    // A proxied dial holds its guard from the spawn, since russh's session task keeps the
    // stream while a key exchange is pending even after this future is dropped.
    let mut guard = None;
    let connected = match (prev, end.proxy_command, end.route) {
        (None, Some(command), _) => {
            let (connected, stop) = proxy_exchange(end, command, env, config, checker).await?;
            guard = Some(stop);
            connected
        }
        (None, None, Some(route)) => {
            let limit = PROXY_CONNECT_TIMEOUT.min(end.connect_timeout);
            let stream = route
                .connect_within(end.host_name, end.port, limit)
                .await
                .map_err(|e| {
                    // `ProxyAuth` names only the proxy, so it passes through as is.
                    if let ConnectError::ProxyConnect {
                        address,
                        message,
                        cause,
                    } = e
                    {
                        end.proxy_unreachable(address, &message, cause)
                    } else {
                        e
                    }
                })?;
            let _ = end.routed.set(());
            let _ = stream.set_nodelay(true);
            client::connect_stream(config, stream, checker).await
        }
        (None, None, None) => {
            let stream = tokio::net::TcpStream::connect((end.host_name, end.port))
                .await
                .map_err(|e| end.unreachable(e.to_string(), io_cause(&e)))?;
            // Nagle only delays the small packets of a query round trip.
            let _ = stream.set_nodelay(true);
            client::connect_stream(config, stream, checker).await
        }
        (Some((jump, jump_login)), _, _) => {
            let channel = jump
                .channel_open_direct_tcpip(end.host_name, u32::from(end.port), "127.0.0.1", 0)
                .await
                .map_err(|e| ConnectError::SshConnect {
                    message: format!(
                        "jump host {jump_login} would not open a channel to {address}: {}",
                        channel_refusal(e)
                    ),
                    address: address.clone(),
                    cause: ConnectReason::Other,
                })?;
            client::connect_stream(config, channel.into_stream(), checker).await
        }
    };
    match connected {
        Ok(handle) => Ok((handle, permit, guard)),
        Err(e) => {
            let verdict = seen.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(refused) = refusal(end, verdict) {
                return Err(refused);
            }
            let why = match end.proxy.get() {
                Some(report) => {
                    // A command that failed by itself is the cause; while it was healthy, the
                    // SSH error is, and the report only adds context.
                    let explained = report.explain().await;
                    if report.failed_by_itself() {
                        explained
                    } else {
                        format!("{e}; {explained}")
                    }
                }
                None => e.to_string(),
            };
            // Fired only now, so a stop it causes cannot hide the command's own exit. Off Unix
            // there is never a guard to fire.
            #[cfg(unix)]
            drop(guard);
            Err(end.unreachable(why, ConnectReason::Other))
        }
    }
}

/// The key exchange over a ProxyCommand started for `end`, whose report `end` keeps, with
/// the guard that stops the command when dropped.
#[cfg(unix)]
async fn proxy_exchange(
    end: &Endpoint<'_>,
    command: &str,
    env: &SshEnv,
    config: Arc<client::Config>,
    checker: Checker,
) -> Result<(Result<Handle<Checker>, russh::Error>, Guard), ConnectError> {
    use super::proxy;
    let (stream, report) = proxy::spawn(env.shell(), command, env.home().dir())
        .map_err(|e| end.unreachable(e, ConnectReason::Other))?;
    let _ = end.proxy.set(report);
    let guard = stream.guard();
    Ok((client::connect_stream(config, stream, checker).await, guard))
}

/// No ProxyCommand runs off Unix.
#[cfg(not(unix))]
async fn proxy_exchange(
    end: &Endpoint<'_>,
    _command: &str,
    _env: &SshEnv,
    _config: Arc<client::Config>,
    _checker: Checker,
) -> Result<(Result<Handle<Checker>, russh::Error>, Guard), ConnectError> {
    Err(end.unreachable(
        "ProxyCommand is not supported on Windows".to_owned(),
        ConnectReason::Other,
    ))
}

/// The host-key error a failed handshake stands for, when the key was what failed it.
fn refusal(end: &Endpoint<'_>, seen: Option<(PublicKey, Verdict)>) -> Option<ConnectError> {
    let (key, verdict) = seen?;
    let (host, port) = (end.host_name.to_owned(), end.port);
    match verdict {
        Verdict::Trusted => None,
        Verdict::Unknown => Some(ConnectError::SshHostKeyUnknown {
            key: HostKey::new(&host, port, key)
                .with_via(end.via.to_vec())
                .with_proxy_command(end.route_proxy.map(str::to_owned)),
            host,
            port,
        }),
        Verdict::Refused {
            file,
            line,
            problem,
        } => Some(ConnectError::SshHostKeyChanged {
            fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
            host,
            port,
            file,
            line,
            problem,
        }),
    }
}

/// The user's `~/.ssh/known_hosts`, then Dbento's own; a missing file is empty, an
/// unreadable one fails rather than being skipped.
fn known_files(env: &SshEnv) -> Result<Vec<KnownFile>, String> {
    let user = env.home.dir().join(".ssh").join("known_hosts");
    [user, env.known_hosts.clone()]
        .into_iter()
        .map(|path| match std::fs::read_to_string(&path) {
            Ok(text) => Ok(KnownFile { path, text }),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(KnownFile {
                path,
                text: String::new(),
            }),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        })
        .collect()
}

/// SHA-256 over `known_files(env)` in order, each file framed by its byte length so a line
/// moved from one file to the other changes it; fails as `known_files` does.
pub(crate) fn known_hosts_digest(env: &SshEnv) -> Result<[u8; 32], String> {
    let mut hasher = Sha256::new();
    for file in known_files(env)? {
        hasher.update((file.text.len() as u64).to_le_bytes());
        hasher.update(file.text.as_bytes());
    }
    Ok(hasher.finalize().into())
}

/// Why opening a channel failed, in words.
fn channel_refusal(e: russh::Error) -> String {
    if let russh::Error::ChannelOpenFailure(failure) = &e {
        return open_failure(failure);
    }
    e.to_string()
}

/// Why the SSH server refused a channel, in words.
fn open_failure(failure: &ChannelOpenFailure) -> String {
    match failure {
        ChannelOpenFailure::AdministrativelyProhibited => {
            "forwarding is not allowed for this login".to_owned()
        }
        ChannelOpenFailure::ConnectFailed => "it could not connect there".to_owned(),
        ChannelOpenFailure::UnknownChannelType => "it does not forward TCP".to_owned(),
        ChannelOpenFailure::ResourceShortage => "it is out of resources".to_owned(),
        ChannelOpenFailure::Other { reason, .. } => reason.clone(),
    }
}

/// Judges the server's key by Dbento's rules and keeps the verdict, so a refused
/// handshake can say which rule refused it.
struct Checker {
    host: String,
    port: u16,
    files: Vec<KnownFile>,
    /// Whether certificates were asked for; one sent unasked is refused.
    certificates: bool,
    seen: Arc<Mutex<Option<(PublicKey, Verdict)>>>,
}

impl client::Handler for Checker {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, russh::Error> {
        let id = Identity {
            host: &self.host,
            port: self.port,
        };
        let (key, verdict) = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => {
                (key.clone(), known_hosts::check(&self.files, &id, key))
            }
            // A certificate is judged by the CA lines and its verdict names the certificate's
            // own key. One sent unasked, or that no CA line covers, refuses with no verdict.
            PublicKeyOrCertificate::Certificate(cert) => {
                let verdict = self
                    .certificates
                    .then(|| known_hosts::check_certificate(&self.files, &id, cert, unix_now()))
                    .flatten();
                let Some(verdict) = verdict else {
                    return Ok(false);
                };
                (PublicKey::new(cert.public_key().clone(), ""), verdict)
            }
        };
        let trusted = verdict == Verdict::Trusted;
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some((key, verdict));
        Ok(trusted)
    }
}

/// Dbento's clock in Unix seconds, for certificate validity; a clock before 1970 reads as 0.
pub(super) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy_route::Protocol;
    use crate::secrets::Secret;
    #[cfg(unix)]
    use crate::ssh::proxy::alive;
    use russh::Preferred;
    use russh::keys::{Algorithm, EcdsaCurve, HashAlg};
    use std::time::Duration;

    #[test]
    fn the_client_config_keeps_alive_and_puts_known_algorithms_first() {
        let p256 = Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP256,
        };
        let c = client_config(true, std::slice::from_ref(&p256), false);
        assert_eq!(c.keepalive_interval, Some(Duration::from_secs(30)));
        assert_eq!(c.keepalive_max, 3);
        assert_eq!(c.preferred.key[0], p256);
        assert_eq!(c.preferred.key.len(), Preferred::DEFAULT.key.len());
        assert!(c.preferred.host_key_certificates.is_empty());
        // A known RSA key moves every RSA signature variant ahead of the rest.
        let c = client_config(true, &[Algorithm::Rsa { hash: None }], false);
        assert!(
            c.preferred.key[..3]
                .iter()
                .all(|a| matches!(a, Algorithm::Rsa { .. }))
        );
        assert_eq!(
            c.preferred.key[0],
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha512)
            }
        );
        let off = client_config(false, &[], false);
        assert_eq!(off.keepalive_interval, None);
        assert_eq!(off.preferred.key, Preferred::DEFAULT.key);
    }

    #[test]
    fn certificate_algorithms_follow_the_key_order_only_when_asked() {
        let p256 = Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP256,
        };
        let on = client_config(true, std::slice::from_ref(&p256), true);
        assert_eq!(on.preferred.host_key_certificates[..], on.preferred.key[..]);
        assert_eq!(on.preferred.host_key_certificates[0], p256);
        let off = client_config(true, std::slice::from_ref(&p256), false);
        assert!(off.preferred.host_key_certificates.is_empty());
    }

    #[test]
    fn a_hop_view_takes_only_its_own_logins_secrets() {
        let hop = SshHop::new(
            "bastion",
            "10.0.0.1",
            22,
            "ops",
            Vec::new(),
            Duration::from_secs(15),
            true,
        );
        // The target's password, even pinned to this very login, is never the hop's.
        let target_only = SshSecrets {
            password: Some(Secret::new("target-pw")),
            key_passphrase: Some(Secret::new("shared-pp")),
            pinned_login: Some(hop.login()),
            ..SshSecrets::default()
        };
        let view = hop_view(&hop, &target_only, (1, 2));
        assert!(view.password.is_none());
        assert!(view.withheld.is_none());
        assert!(view.auth.is_none());
        assert!(view.hop_passphrase.is_none());
        assert_eq!(view.passphrase.map(Secret::expose), Some("shared-pp"));
        assert_eq!(view.hop, Some((1, 2)));
        assert_eq!(
            (view.user, view.host_name, view.port),
            ("ops", "10.0.0.1", 22)
        );
        let mine = target_only.clone().with_hop(
            &hop.login(),
            Some(Secret::new("hop-pw")),
            Some(Secret::new("hop-pp")),
        );
        let view = hop_view(&hop, &mine, (1, 2));
        assert_eq!(view.password.map(Secret::expose), Some("hop-pw"));
        assert_eq!(view.hop_passphrase.map(Secret::expose), Some("hop-pp"));
        let other = target_only.with_hop("ops@10.0.0.2:22", Some(Secret::new("other-pw")), None);
        assert!(
            hop_view(&hop, &other, (1, 2)).password.is_none(),
            "another login's password stays put"
        );
    }

    #[tokio::test]
    async fn a_link_without_a_target_is_closed_and_names_no_route() {
        let link = SshLink::unopened();
        assert!(link.is_closed());
        assert!(link.route().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_connect_budget_stops_counting_while_a_prompt_is_open() {
        let budget = Budget::default();
        let end = Endpoint {
            host_name: "h",
            port: 22,
            keepalive: false,
            connect_timeout: Duration::from_secs(2),
            via: &[],
            hop: None,
            proxy_command: None,
            route_proxy: None,
            proxy: OnceLock::new(),
            route: None,
            routed: OnceLock::new(),
        };
        let paused = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let pause = budget.pause();
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(pause);
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok::<_, ConnectError>(7)
        };
        assert_eq!(within_budget(&end, &budget, paused).await.unwrap(), 7);
        let slow = async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok::<_, ConnectError>(7)
        };
        match within_budget(&end, &budget, slow).await {
            Err(ConnectError::SshConnect { message, .. }) => {
                assert!(message.contains("no answer within 2 s"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_person_answering_never_runs_down_the_connect_budget() {
        use super::super::kbd::{KbdMode, Round, Unanswered, answer_round};
        struct Never;
        impl crate::SshPrompt for Never {
            fn ask(
                &self,
                _: crate::SshPromptRequest,
            ) -> std::pin::Pin<
                Box<
                    dyn Future<Output = Result<Vec<crate::Secret>, crate::SshPromptCancelled>>
                        + Send,
                >,
            > {
                Box::pin(std::future::pending())
            }
        }
        let budget = Budget::default();
        let prompter = crate::SshPrompter::new(Never);
        let round = Round {
            connection: "pg",
            login: "ops@db:22",
            hop: None,
            mode: KbdMode::AskPerson,
            stored: None,
            fill_allowed: true,
            password_refused: false,
            prompter: Some(&prompter),
            budget: &budget,
        };
        let end = Endpoint {
            host_name: "h",
            port: 22,
            keepalive: false,
            connect_timeout: Duration::from_secs(2),
            via: &[],
            hop: None,
            proxy_command: None,
            route_proxy: None,
            proxy: OnceLock::new(),
            route: None,
            routed: OnceLock::new(),
        };
        // A 2 s budget around a question nobody answers: the ask's own cap ends it, not the budget.
        let asked = async {
            Ok::<_, ConnectError>(answer_round(1, &round, "", "", &[("Code: ", true)]).await)
        };
        let got = within_budget(&end, &budget, asked).await.unwrap();
        assert_eq!(got.err(), Some(Unanswered::TimedOut));
    }

    /// The first server of a route, at 10.0.0.5:22, dialled through `cmd`.
    #[cfg(unix)]
    fn proxied(cmd: &str, timeout: Duration) -> Endpoint<'_> {
        Endpoint {
            host_name: "10.0.0.5",
            port: 22,
            keepalive: false,
            connect_timeout: timeout,
            via: &[],
            hop: None,
            proxy_command: Some(cmd),
            route_proxy: Some(cmd),
            proxy: OnceLock::new(),
            route: None,
            routed: OnceLock::new(),
        }
    }

    #[cfg(unix)]
    fn quiet_env(dir: &Path) -> SshEnv {
        SshEnv::new(SshHome::new(dir, "tester"), dir.join("dbento_known_hosts"))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_proxy_that_exits_reports_its_status_and_stderr_as_the_connect_error() {
        let _serial = crate::ssh::proxy::SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let cmd = "sh -c 'echo no route to instance >&2; exit 3'";
        let end = proxied(cmd, Duration::from_secs(5));
        match key_exchange(None, &end, &quiet_env(dir.path()), true).await {
            Err(ConnectError::SshConnect {
                address, message, ..
            }) => {
                assert_eq!(address, "10.0.0.5:22");
                assert!(
                    message.contains(&format!("ProxyCommand `{cmd}`")),
                    "{message}"
                );
                assert!(message.contains("exit status: 3"), "{message}");
                assert!(message.contains("no route to instance"), "{message}");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("a proxy that exits cannot carry a handshake"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_parser_env_uses_bin_sh_and_the_user_env_uses_the_users_shell() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            quiet_env(dir.path()).shell(),
            Path::new("/bin/sh"),
            "SshEnv::new"
        );
        let Some(env) = SshEnv::from_env(&StatePaths::in_dir(dir.path())) else {
            panic!("the test runner has a home and a user");
        };
        let want = crate::ssh::proxy::shell_from(std::env::var_os("SHELL").as_deref());
        assert_eq!(env.shell(), want.as_path(), "SshEnv::from_env");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_test_environment_runs_the_proxycommand_under_bin_sh() {
        let _serial = crate::ssh::proxy::SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        // The outer shell expands the bare `$0` to its own name; the inner sh prints it and fails.
        let cmd = "/bin/sh -c 'echo shell=$1 >&2; exit 3' x $0";
        let end = proxied(cmd, Duration::from_secs(5));
        match key_exchange(None, &end, &quiet_env(dir.path()), true).await {
            Err(ConnectError::SshConnect { message, .. }) => {
                assert!(message.contains("shell=/bin/sh"), "{message}");
                assert!(message.contains("exit status: 3"), "{message}");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("a proxy that exits cannot carry a handshake"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_proxy_keeps_the_ssh_error_beside_its_report() {
        let _serial = crate::ssh::proxy::SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        // A 300-byte line with no newline is no SSH banner; the command itself stays healthy.
        let end = proxied(
            "sh -c 'printf %0300d 0; exec sleep 60'",
            Duration::from_secs(5),
        );
        match key_exchange(None, &end, &quiet_env(dir.path()), true).await {
            Err(ConnectError::SshConnect { message, .. }) => {
                assert!(message.contains("invalid SSH version string"), "{message}");
                assert!(message.contains("ProxyCommand `sh -c"), "{message}");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("no SSH server answered"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_silent_proxy_times_out_with_its_stderr_tail() {
        let _serial = crate::ssh::proxy::SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let end = proxied(
            "sh -c 'echo waiting for the instance >&2; exec sleep 60'",
            Duration::from_secs(1),
        );
        let env = quiet_env(dir.path());
        let got = within_budget(
            &end,
            &Budget::default(),
            key_exchange(None, &end, &env, true),
        )
        .await;
        match got {
            Err(ConnectError::SshConnect { message, .. }) => {
                assert!(message.contains("no answer within 1 s"), "{message}");
                assert!(message.contains("waiting for the instance"), "{message}");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("nothing answered"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_abandoned_key_exchange_stops_the_proxy_and_its_children() {
        let _serial = crate::ssh::proxy::SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("child.pid");
        // A valid server banner and then silence: russh reads the banner, moves the stream
        // into its spawned session task and waits there for the server's KEXINIT.
        let cmd = format!(
            "sh -c 'sleep 60 & echo $! > {}; printf \"SSH-2.0-stall\\r\\n\"; exec sleep 60'",
            file.display()
        );
        let end = proxied(&cmd, Duration::from_secs(30));
        let env = quiet_env(dir.path());
        let abandoned =
            tokio::time::timeout(Duration::from_secs(1), key_exchange(None, &end, &env, true))
                .await;
        assert!(abandoned.is_err(), "the exchange stalls past the banner");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let child: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&file)
                && let Ok(pid) = text.trim().parse()
            {
                break pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no pid in {}",
                file.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while alive(child) {
            assert!(
                std::time::Instant::now() < deadline,
                "the proxy's child outlived the connect"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    const BASTION: &str = "bastion.invalid";

    /// A workspace whose `c` names an HTTP proxy on 127.0.0.1:`port`. The SSH side comes from
    /// a hand-built `ResolvedSsh`, so `c` needs no ssh table and loads under every validator.
    fn proxied_ws(port: u16) -> Workspace {
        let text = format!(
            "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.c.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = {port}\nuser = \"alice\"\n"
        );
        Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
    }

    /// `BASTION`:22 as resolved, behind `jumps`, dialled through `command` when it is first.
    fn bastion(jumps: Vec<SshHop>, command: Option<&str>) -> ResolvedSsh {
        ResolvedSsh {
            alias: BASTION.to_owned(),
            host_name: BASTION.to_owned(),
            port: 22,
            user: "ops".to_owned(),
            identity_files: Vec::new(),
            identity_agent: crate::IdentityAgent::Default,
            identities_only: false,
            certificate_files: Vec::new(),
            auth: None,
            keepalive: false,
            connect_timeout: Duration::from_secs(5),
            jumps,
            proxy_command: command.map(str::to_owned),
        }
    }

    fn jump(alias: &str, command: Option<&str>) -> SshHop {
        let mut hop = SshHop::new(
            alias,
            alias,
            22,
            "ops",
            Vec::new(),
            Duration::from_secs(5),
            false,
        );
        hop.proxy_command = command.map(str::to_owned);
        hop
    }

    fn plain_env(dir: &Path) -> SshEnv {
        SshEnv::new(SshHome::new(dir, "tester"), dir.join("dbento_known_hosts"))
    }

    fn closed_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// A listener that answers each request once with `reply` (never, for `None`) and keeps
    /// every socket open.
    async fn answering(reply: Option<&'static [u8]>) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut s, _)) = listener.accept().await {
                if let Some(reply) = reply {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let _ = s.write_all(reply).await;
                }
                held.push(s);
            }
        });
        port
    }

    fn failed(got: Result<SshLink, ConnectError>) -> ConnectError {
        match got {
            Ok(_) => panic!("the link opened"),
            Err(e) => e,
        }
    }

    #[tokio::test]
    async fn a_proxy_beside_a_first_hop_proxycommand_is_refused_before_any_dial() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let command = format!("sh -c 'touch {}'", marker.display());
        let ws = proxied_ws(closed_port());
        let conn = ws.declared("c").unwrap();
        let env = plain_env(dir.path());
        for (resolved, first) in [
            (bastion(Vec::new(), Some(&command)), BASTION),
            (bastion(vec![jump("hop", Some(&command))], None), "hop"),
        ] {
            let got = SshLink::open(conn, &resolved, &env, &SshSecrets::default(), None).await;
            let e = failed(got);
            let ConnectError::SshUnsupported { message } = &e else {
                panic!("{first}: {e:?}")
            };
            assert_eq!(
                *message,
                format!(
                    "the connection names a proxy and ~/.ssh/config gives the first SSH server `{first}` a ProxyCommand; use one"
                )
            );
        }
        assert!(!marker.exists(), "the ProxyCommand never ran");
    }

    #[tokio::test]
    async fn the_first_ssh_server_is_dialled_through_the_proxy_never_directly() {
        let dir = tempfile::tempdir().unwrap();
        let dead = closed_port();
        let ws = proxied_ws(dead);
        let conn = ws.declared("c").unwrap();
        let env = plain_env(dir.path());
        for (resolved, place) in [
            (bastion(Vec::new(), None), format!("{BASTION}:22")),
            (
                bastion(vec![jump("jump.invalid", None)], None),
                "jump.invalid:22 (jump host 1 of 1)".to_owned(),
            ),
        ] {
            let got = SshLink::open(conn, &resolved, &env, &SshSecrets::default(), None).await;
            let e = failed(got);
            let ConnectError::ProxyConnect {
                address, message, ..
            } = &e
            else {
                panic!("{place}: {e:?}")
            };
            assert_eq!(*address, format!("127.0.0.1:{dead}"));
            assert!(
                message.starts_with(&format!("while dialling the SSH server {place}: ")),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn a_proxy_that_wants_a_login_we_lack_is_proxy_auth() {
        let dir = tempfile::tempdir().unwrap();
        let port = answering(Some(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")).await;
        let ws = proxied_ws(port);
        let conn = ws.declared("c").unwrap();
        let env = plain_env(dir.path());
        let got = SshLink::open(
            conn,
            &bastion(Vec::new(), None),
            &env,
            &SshSecrets::default(),
            None,
        )
        .await;
        let e = failed(got);
        let ConnectError::ProxyAuth { address } = &e else {
            panic!("{e:?}")
        };
        assert_eq!(*address, format!("127.0.0.1:{port}"));
    }

    #[tokio::test]
    async fn a_stalled_proxy_is_a_proxy_timeout_within_the_ssh_connect_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let port = answering(None).await;
        let ws = proxied_ws(port);
        let conn = ws.declared("c").unwrap();
        let mut resolved = bastion(Vec::new(), None);
        resolved.connect_timeout = Duration::from_secs(1);
        let started = std::time::Instant::now();
        let got = SshLink::open(
            conn,
            &resolved,
            &plain_env(dir.path()),
            &SshSecrets::default(),
            None,
        )
        .await;
        let e = failed(got);
        let ConnectError::ProxyConnect { message, .. } = &e else {
            panic!("{e:?}")
        };
        assert_eq!(
            *message,
            format!("while dialling the SSH server {BASTION}:22: timed out")
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_budget_running_out_before_the_proxy_answered_is_a_proxy_timeout() {
        let route = ProxyRoute::new(Protocol::Http, "127.0.0.1", 3128, None, None);
        let end = Endpoint {
            host_name: BASTION,
            port: 22,
            keepalive: false,
            connect_timeout: Duration::from_secs(2),
            via: &[],
            hop: Some((1, 2)),
            proxy_command: None,
            route_proxy: None,
            proxy: OnceLock::new(),
            route: Some(&route),
            routed: OnceLock::new(),
        };
        let stuck = std::future::pending::<Result<(), ConnectError>>();
        match within_budget(&end, &Budget::default(), stuck).await {
            Err(ConnectError::ProxyConnect {
                address,
                message,
                cause,
            }) => {
                assert_eq!(address, "127.0.0.1:3128");
                assert_eq!(
                    message,
                    format!(
                        "while dialling the SSH server {BASTION}:22 (jump host 1 of 2): timed out"
                    )
                );
                let after = Duration::from_secs(2);
                assert_eq!(cause, ConnectReason::TimedOut { after });
            }
            other => panic!("{other:?}"),
        }
        let _ = end.routed.set(());
        let stuck = std::future::pending::<Result<(), ConnectError>>();
        match within_budget(&end, &Budget::default(), stuck).await {
            Err(ConnectError::SshConnect { message, .. }) => {
                assert!(message.contains("no answer within 2 s"), "{message}");
            }
            other => panic!("past the proxy it is the SSH server's silence: {other:?}"),
        }
    }

    #[test]
    fn only_the_first_server_dialled_carries_the_route() {
        let route = ProxyRoute::new(Protocol::Http, "127.0.0.1", 3128, None, None);
        let direct = bastion(Vec::new(), None);
        assert!(Endpoint::target(&direct, &[], Some(&route)).route.is_some());
        let chained = bastion(vec![jump("hop", None)], None);
        let via = vec!["ops@hop:22".to_owned()];
        assert!(
            Endpoint::target(&chained, &via, Some(&route))
                .route
                .is_none()
        );
    }

    #[test]
    fn a_built_env_reads_only_the_variables_a_test_gave_it() {
        let env = SshEnv::new(SshHome::new("/h", "t"), "/k").with_var("MYSOCK", "/run/a.sock");
        assert_eq!(
            env.var("MYSOCK"),
            Some(std::ffi::OsString::from("/run/a.sock"))
        );
        assert_eq!(env.var("PATH"), None, "never the process environment");
        assert_eq!(SshEnv::new(SshHome::new("/h", "t"), "/k").var("PATH"), None);
    }

    #[test]
    fn the_process_environment_is_a_marker_never_a_copy() {
        let env = SshEnv {
            vars: EnvVars::Process,
            ..SshEnv::new(SshHome::new("/h", "t"), "/k")
        };
        assert_eq!(env.var("PATH"), std::env::var_os("PATH"));
        let shown = format!("{env:?}");
        let path = std::env::var("PATH").unwrap_or_default();
        assert!(path.len() < 2 || !shown.contains(&path), "{shown}");
    }
}
