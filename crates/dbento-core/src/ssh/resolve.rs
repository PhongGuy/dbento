//! Resolution of a connection's `ssh` table through the user's `~/.ssh/config`.
//!
//! `dbento.toml` fields win; the config fills the gaps. With an OpenSSH client set, `ssh -G`
//! resolves the alias; without one a parser does, refusing `Match` and `%` tokens. Constructs
//! dbento cannot honour (the proxies, host-key overrides) refuse rather than half-apply.

use super::jump::{build_chain, parse_entries};
use super::{config_read, openssh, ssh_g};
use crate::session::withheld::first_flagged;
use crate::workspace::{ConnectionConfig, JumpSpec, SshAuth, SshConfig, Workspace};
use dbento_workspace::{FieldKind, shown};
use ssh2_config::{HostParams, SshConfig as OpenSshConfig};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DEFAULT_PORT: u16 = 22;
/// The total time for every `ssh -G` call one resolve makes: the target alias and all of its
/// jump hosts share it, so a slow machine gets room and a hang stops once.
const OPENSSH_BUDGET: Duration = Duration::from_secs(30);
pub(super) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// The keys OpenSSH tries when nothing names one, in its order.
pub(super) const DEFAULT_KEYS: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];
/// The most jump hosts a route may pass through.
pub const MAX_JUMPS: usize = 8;

/// The home whose `.ssh/config` and default keys are read, the OS user name, and the
/// OpenSSH client that resolves aliases, if any.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SshHome {
    pub(super) dir: PathBuf,
    pub(super) user: String,
    /// The `ssh` program and the `-F` config it reads (`None`: its own defaults).
    pub(super) openssh: Option<(PathBuf, Option<PathBuf>)>,
}

impl SshHome {
    /// A home at `dir` whose OS user is `user`, resolved by the parser alone.
    pub fn new(dir: impl Into<PathBuf>, user: impl Into<String>) -> SshHome {
        SshHome {
            dir: dir.into(),
            user: user.into(),
            openssh: None,
        }
    }

    /// This home resolved through `program -G`, reading `config` with `-F` when given.
    #[must_use]
    pub fn with_openssh(self, program: impl Into<PathBuf>, config: Option<PathBuf>) -> SshHome {
        SshHome {
            openssh: Some((program.into(), config)),
            ..self
        }
    }

    /// The running user's home and name (`$USER`, else `$USERNAME`), with Windows' own
    /// OpenSSH under `%SystemRoot%` when present, else the first `ssh` on PATH; `None` when the
    /// home or name is unknown.
    pub fn from_env() -> Option<SshHome> {
        let dir = dirs::home_dir()?;
        let user = ["USER", "USERNAME"]
            .into_iter()
            .find_map(|var| std::env::var(var).ok().filter(|u| !u.is_empty()))?;
        let home = SshHome::new(dir, user);
        #[cfg(windows)]
        let system_root = std::env::var_os("SystemRoot");
        #[cfg(not(windows))]
        let system_root: Option<OsString> = None;
        Some(
            match openssh::locate(system_root.as_deref(), std::env::var_os("PATH").as_deref()) {
                Some(program) => home.with_openssh(program, None),
                None => home,
            },
        )
    }

    /// The home directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// Which ssh-agent a host signs in with, as the SSH config's IdentityAgent left it.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum IdentityAgent {
    /// Unset, `SSH_AUTH_SOCK` or `$SSH_AUTH_SOCK`: the agent the environment names.
    #[default]
    Default,
    /// `none`: no agent is asked.
    Off,
    /// A path: a Unix socket, or a named pipe on Windows.
    Socket(PathBuf),
    /// `$NAME`: the variable naming the socket, read when connecting.
    Var(String),
}

/// A connection's SSH endpoint once `dbento.toml` and `~/.ssh/config` are merged.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResolvedSsh {
    /// `ssh.host` as written.
    pub alias: String,
    /// `HostName`, else the alias.
    pub host_name: String,
    /// `dbento.toml`, else `Port`, else 22.
    pub port: u16,
    /// `dbento.toml`, else `User`, else the home's OS user.
    pub user: String,
    /// The private keys to try, in order.
    pub identity_files: Vec<PathBuf>,
    /// The ssh-agent this host signs in with.
    pub identity_agent: IdentityAgent,
    /// IdentitiesOnly: offer only the keys and certificates the config names.
    pub identities_only: bool,
    /// The CertificateFile certificates to offer, in order.
    pub certificate_files: Vec<PathBuf>,
    /// How the tunnel signs in, if written.
    pub auth: Option<SshAuth>,
    /// Whether the tunnel sends keepalives.
    pub keepalive: bool,
    /// `ConnectTimeout`, else 15 seconds.
    pub connect_timeout: Duration,
    /// The jump hosts the tunnel passes through, outermost first; empty when direct.
    pub jumps: Vec<SshHop>,
    /// The expanded ProxyCommand that dials this endpoint; set only on the first server dialled.
    pub proxy_command: Option<String>,
}

/// One jump host on the way to the SSH server, resolved from its own config alone: it
/// signs in by agent or key, never by password.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SshHop {
    /// The jump entry's host as written.
    pub alias: String,
    /// `HostName`, else the alias.
    pub host_name: String,
    /// The entry's port, else `Port`, else 22.
    pub port: u16,
    /// The entry's user, else `User`, else the home's OS user.
    pub user: String,
    /// The private keys to try, in order.
    pub identity_files: Vec<PathBuf>,
    /// The ssh-agent this host signs in with.
    pub identity_agent: IdentityAgent,
    /// IdentitiesOnly: offer only the keys and certificates the config names.
    pub identities_only: bool,
    /// The CertificateFile certificates to offer, in order.
    pub certificate_files: Vec<PathBuf>,
    /// `ConnectTimeout`, else 15 seconds.
    pub connect_timeout: Duration,
    /// Whether this hop sends keepalives, inherited from the connection.
    pub keepalive: bool,
    /// The expanded ProxyCommand that dials this endpoint; set only on the first server dialled.
    pub proxy_command: Option<String>,
}

impl SshHop {
    /// `user@host_name:port`, how the hop is named in errors and routes.
    pub fn login(&self) -> String {
        format!("{}@{}:{}", self.user, self.host_name, self.port)
    }

    /// A hop from its resolved parts.
    #[doc(hidden)]
    pub fn new(
        alias: &str,
        host_name: &str,
        port: u16,
        user: &str,
        identity_files: Vec<PathBuf>,
        connect_timeout: Duration,
        keepalive: bool,
    ) -> SshHop {
        SshHop {
            alias: alias.to_owned(),
            host_name: host_name.to_owned(),
            port,
            user: user.to_owned(),
            identity_files,
            identity_agent: IdentityAgent::Default,
            identities_only: false,
            certificate_files: Vec::new(),
            connect_timeout,
            keepalive,
            proxy_command: None,
        }
    }
}

impl ResolvedSsh {
    /// `user@host_name:port`, the login an SSH password is pinned to.
    pub fn login(&self) -> String {
        format!("{}@{}:{}", self.user, self.host_name, self.port)
    }
}

/// Why a connection's `ssh` table could not be resolved.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SshResolveError {
    /// The ssh config uses a construct dbento cannot honour yet.
    #[error(
        "ssh host `{alias}`: {construct} in {} (or a file it includes{}) is not supported yet; set host, port, user and identity_file in dbento.toml instead",
        file.display(),
        if *by_ssh { ", or the system ssh_config" } else { "" }
    )]
    Unsupported {
        /// `ssh.host` as written, or the jump entry's host when a jump host holds it.
        alias: String,
        /// "Match", "ProxyCommand", "a % token", "an IdentityAgent token", or with `ssh -G`
        /// "ProxyCommand behind a jump host", "ProxyUseFdpass", "an unsafe value in a
        /// ProxyCommand token" or a host-key override such as "HostKeyAlias".
        construct: &'static str,
        /// The main config file; the construct may be in a file it includes.
        file: PathBuf,
        /// Whether `ssh -G` resolved the host, so the system ssh_config may hold the construct.
        by_ssh: bool,
    },
    /// `~/.ssh/config`, or a file it includes, exists but could not be read or parsed.
    #[error(
        "cannot read {}{}{}: {message}",
        path.display(),
        line.map(|n| format!(":{n}")).unwrap_or_default(),
        keyword.as_ref().map(|k| format!(" ({k})")).unwrap_or_default()
    )]
    Config {
        /// The file holding the fault: the main config, or an included file when it is there.
        path: PathBuf,
        /// The 1-based line of the fault, when known.
        line: Option<usize>,
        /// The keyword on that line, when known.
        keyword: Option<String>,
        /// The reader's or parser's reason.
        message: String,
    },
    /// The connection is direct.
    #[error("the connection has no ssh table")]
    NoSsh,
    /// The OpenSSH client failed or printed output that cannot be used; never retried with
    /// the parser.
    #[error("ssh host `{alias}`: {} -G failed: {message}", program.display())]
    OpenSsh {
        /// `ssh.host` as written.
        alias: String,
        /// The `ssh` program run.
        program: PathBuf,
        /// What went wrong, with ssh's stderr tail when it exited non-zero.
        message: String,
    },
    /// The jump route cannot be built: a loop, more than [`MAX_JUMPS`] hosts, an endpoint
    /// that appears twice, or a ProxyJump entry that cannot be read.
    #[error("ssh host `{alias}`: {message}")]
    Jump {
        /// The host whose route is refused.
        alias: String,
        /// What is wrong with the route.
        message: String,
    },
    /// `ssh.host` holds characters ssh would read as an option, a user or a port.
    #[error(
        "ssh host `{alias}` may hold only letters, digits, `.`, `-`, `_` and `:`, and must not start with `-`"
    )]
    BadHost {
        /// `ssh.host` as written.
        alias: String,
    },
    /// `ssh.host` holds what looks like a login, which `ssh` would never look up.
    #[error(
        "`{field}` looks like it holds a login. Keep only the address there; a password belongs in the keychain, never in dbento.toml."
    )]
    LoginInField {
        /// The field's key in `dbento.toml`, never its value.
        field: &'static str,
    },
    /// Any other failure on a connection with a field that may hold a login: `ssh` and its config
    /// may repeat that field, so nothing they said is shown.
    #[error("{reason} {}", crate::session::withheld::because(field))]
    Withheld {
        /// The flagged field's key in `dbento.toml`, never its value.
        field: &'static str,
        /// What failed, in fixed words.
        reason: &'static str,
    },
}

impl SshResolveError {
    /// This error as `conn` may show it: unchanged, or without its words when a field is flagged.
    fn withheld(self, conn: &ConnectionConfig) -> SshResolveError {
        let Some(field) = first_flagged(conn) else {
            return self;
        };
        match self {
            SshResolveError::NoSsh
            | SshResolveError::LoginInField { .. }
            | SshResolveError::Withheld { .. } => self,
            SshResolveError::Unsupported { .. }
            | SshResolveError::Config { .. }
            | SshResolveError::OpenSsh { .. }
            | SshResolveError::Jump { .. }
            | SshResolveError::BadHost { .. } => SshResolveError::Withheld {
                field,
                reason: "the SSH settings could not be read.",
            },
        }
    }
}

/// Merges `conn`'s `ssh` table with `home`'s `~/.ssh/config`, failing closed on any construct
/// dbento cannot honour. Relative key paths are read against `ws_dir`. While a field of `conn` may
/// hold a login, no error quotes `ssh` or its config.
pub fn resolve_ssh(
    conn: &ConnectionConfig,
    ws_dir: &Path,
    home: &SshHome,
) -> Result<ResolvedSsh, SshResolveError> {
    resolve_ungated(conn, ws_dir, home).map_err(|e| e.withheld(conn))
}

/// [`resolve_ssh`] with its errors as they come, for a caller that tells their kinds apart and
/// withholds their words itself.
pub(crate) fn resolve_ungated(
    conn: &ConnectionConfig,
    ws_dir: &Path,
    home: &SshHome,
) -> Result<ResolvedSsh, SshResolveError> {
    let ssh = conn.ssh().ok_or(SshResolveError::NoSsh)?;
    if let Some((program, config)) = &home.openssh {
        return resolve_with_openssh(
            conn,
            ssh,
            ws_dir,
            home,
            program,
            config.as_deref(),
            OPENSSH_BUDGET,
            cfg!(unix),
        );
    }
    let alias = ssh.host();
    let file = home.dir.join(".ssh").join("config");
    let config = config_read::read(&file, &home.dir, alias)?;
    let unsupported = |construct| SshResolveError::Unsupported {
        alias: alias.to_owned(),
        construct,
        file: file.clone(),
        by_ssh: false,
    };

    // The parser's Match evaluation differs from OpenSSH's (no exec, no canonical pass), so any
    // Match block anywhere, included files too, refuses before a query could apply it.
    if config
        .get_hosts()
        .iter()
        .any(|host| host.criteria.is_some())
    {
        return Err(unsupported("Match"));
    }
    let params = config.query(alias);
    if proxied(&params) {
        return Err(unsupported("ProxyCommand"));
    }
    let (identity_agent, identities_only, certificate_files) =
        identity_keys(&params, home, &unsupported)?;

    // A `%` token is refused only in a value actually taken; one dbento.toml overrides is unused.
    let config_user = params.user.filter(|_| ssh.user().is_none());
    let config_keys = params
        .identity_file
        .filter(|_| ssh.identity_file().is_none())
        .unwrap_or_default();
    if tokened(
        params.host_name.as_ref(),
        config_user.as_ref(),
        &config_keys,
    ) {
        return Err(unsupported("a % token"));
    }

    let identity_files = match ssh.identity_file() {
        Some(written) => vec![expand_key(written, home, ws_dir)],
        None if !config_keys.is_empty() => config_keys,
        None => default_keys(home),
    };
    // A written `jump` list replaces the host's own ProxyJump, which is then never read.
    let entries = match ssh.jump() {
        Some(written) => written.to_vec(),
        None => own_entries(alias, params.proxy_jump.as_deref())?,
    };
    let mut resolved = ResolvedSsh {
        alias: alias.to_owned(),
        host_name: params.host_name.unwrap_or_else(|| alias.to_owned()),
        port: ssh.port().or(params.port).unwrap_or(DEFAULT_PORT),
        user: ssh
            .user()
            .map(str::to_owned)
            .or(config_user)
            .unwrap_or_else(|| home.user.clone()),
        identity_files,
        identity_agent,
        identities_only,
        certificate_files,
        auth: ssh.auth(),
        keepalive: ssh.keepalive(),
        connect_timeout: params.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT),
        jumps: Vec::new(),
        proxy_command: None,
    };
    let keepalive = ssh.keepalive();
    let mut hop = |entry: &JumpSpec, honour_own: bool| {
        parser_hop(&config, &file, home, keepalive, entry, honour_own)
    };
    resolved.jumps = build_chain(
        alias,
        (&resolved.host_name, resolved.port),
        &entries,
        &mut hop,
    )?;
    Ok(resolved)
}

/// One jump entry resolved by the parser from its own Host block alone: the entry's user and
/// port win over the block's, and its ProxyCommand or a `%` token in a taken value refuses.
fn parser_hop(
    config: &OpenSshConfig,
    file: &Path,
    home: &SshHome,
    keepalive: bool,
    entry: &JumpSpec,
    honour_own: bool,
) -> Result<(SshHop, Vec<JumpSpec>), SshResolveError> {
    let alias = entry.host();
    let unsupported = |construct| SshResolveError::Unsupported {
        alias: alias.to_owned(),
        construct,
        file: file.to_owned(),
        by_ssh: false,
    };
    let params = config.query(alias);
    if proxied(&params) {
        return Err(unsupported("ProxyCommand"));
    }
    let (identity_agent, identities_only, certificate_files) =
        identity_keys(&params, home, &unsupported)?;
    let config_user = params.user.filter(|_| entry.user().is_none());
    let config_keys = params.identity_file.unwrap_or_default();
    if tokened(
        params.host_name.as_ref(),
        config_user.as_ref(),
        &config_keys,
    ) {
        return Err(unsupported("a % token"));
    }
    let own = if honour_own {
        own_entries(alias, params.proxy_jump.as_deref())?
    } else {
        Vec::new()
    };
    let hop = SshHop {
        alias: alias.to_owned(),
        host_name: params.host_name.unwrap_or_else(|| alias.to_owned()),
        port: entry.port().or(params.port).unwrap_or(DEFAULT_PORT),
        user: entry
            .user()
            .map(str::to_owned)
            .or(config_user)
            .unwrap_or_else(|| home.user.clone()),
        identity_files: if config_keys.is_empty() {
            default_keys(home)
        } else {
            config_keys
        },
        identity_agent,
        identities_only,
        certificate_files,
        connect_timeout: params.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT),
        keepalive,
        proxy_command: None,
    };
    Ok((hop, own))
}

/// `alias`'s own ProxyJump as entries; an unreadable entry refuses the route.
fn own_entries(alias: &str, raw: Option<&[String]>) -> Result<Vec<JumpSpec>, SshResolveError> {
    let words: Vec<&str> = raw.unwrap_or_default().iter().map(String::as_str).collect();
    parse_entries(&words).map_err(|message| SshResolveError::Jump {
        alias: alias.to_owned(),
        message,
    })
}

/// A host's IdentityAgent, IdentitiesOnly and CertificateFiles as the parser reads them; all
/// are always taken, so a `%` token in any path refuses. The parser already rejected a flag
/// word OpenSSH would.
fn identity_keys(
    params: &HostParams,
    home: &SshHome,
    unsupported: &dyn Fn(&'static str) -> SshResolveError,
) -> Result<(IdentityAgent, bool, Vec<PathBuf>), SshResolveError> {
    let identity_agent = match params.identity_agent.as_deref() {
        None => IdentityAgent::Default,
        Some(value) if value.contains('%') => return Err(unsupported("a % token")),
        Some(value) => identity_agent(value, home).map_err(unsupported)?,
    };
    // ssh2-config has already expanded a leading `~`; anything still relative is the home's.
    let certs = params.certificate_file.as_deref().unwrap_or_default();
    if certs
        .iter()
        .any(|cert| cert.to_string_lossy().contains('%'))
    {
        return Err(unsupported("a % token"));
    }
    let certificate_files = certs.iter().map(|cert| home.dir.join(cert)).collect();
    Ok((
        identity_agent,
        params.identities_only.unwrap_or(false),
        certificate_files,
    ))
}

/// Whether a `%` token sits in a value the parser would take; it cannot expand them.
fn tokened(host_name: Option<&String>, user: Option<&String>, keys: &[PathBuf]) -> bool {
    host_name.into_iter().chain(user).any(|v| v.contains('%'))
        || keys.iter().any(|key| key.to_string_lossy().contains('%'))
}

/// OpenSSH's default keys that exist in the home, in its order.
fn default_keys(home: &SshHome) -> Vec<PathBuf> {
    DEFAULT_KEYS
        .iter()
        .map(|name| home.dir.join(".ssh").join(name))
        .filter(|path| path.is_file())
        .collect()
}

/// `conn` (whose ssh table is `ssh`) resolved by `program -G` against a `-F none` baseline,
/// run in the SSH home so a relative key path means the same to ssh and to dbento. All calls
/// share `budget`; every failure refuses. Without `proxies_run` every ProxyCommand refuses.
#[expect(
    clippy::too_many_arguments,
    reason = "the resolve inputs plus the platform seam tests flip"
)]
fn resolve_with_openssh(
    conn: &ConnectionConfig,
    ssh: &SshConfig,
    ws_dir: &Path,
    home: &SshHome,
    program: &Path,
    config: Option<&Path>,
    budget: Duration,
    proxies_run: bool,
) -> Result<ResolvedSsh, SshResolveError> {
    // One deadline for the whole resolve: each later call gets only the time the earlier
    // ones left.
    let deadline = Instant::now() + budget;
    let alias = ssh.host();
    if !openssh::valid_alias(alias) {
        let holds_login = shown(FieldKind::SshHost, alias) != alias;
        return Err(if holds_login {
            SshResolveError::LoginInField { field: "ssh.host" }
        } else {
            SshResolveError::BadHost {
                alias: alias.to_owned(),
            }
        });
    }
    let failed = |alias: &str, message: String| SshResolveError::OpenSsh {
        alias: alias.to_owned(),
        program: program.to_path_buf(),
        message,
    };
    let refused = |alias: &str, refusal: ssh_g::Refusal| match refusal {
        ssh_g::Refusal::Unsupported(construct) => SshResolveError::Unsupported {
            alias: alias.to_owned(),
            construct,
            file: config.map_or_else(|| home.dir.join(".ssh").join("config"), Path::to_path_buf),
            by_ssh: true,
        },
        ssh_g::Refusal::Malformed(message) => failed(alias, message),
        ssh_g::Refusal::Jump(message) => SshResolveError::Jump {
            alias: alias.to_owned(),
            message,
        },
    };
    // The real and the `-F none` baseline output for `alias`, with `overlay` before `--`.
    let outputs = |alias: &str, overlay: &[OsString]| {
        let call = |file: Option<&std::ffi::OsStr>| {
            let mut args: Vec<OsString> = vec!["-G".into()];
            if let Some(file) = file {
                args.extend(["-F".into(), file.to_owned()]);
            }
            args.extend(overlay.iter().cloned());
            args.extend(["--".into(), alias.into()]);
            let out = openssh::run(program, &args, &home.dir, deadline).map_err(|e| match e {
                openssh::RunError::TimedOut => failed(
                    alias,
                    format!(
                        "did not finish within {budget:?} (all ssh -G calls for this host and its jump hosts share that time); a slow Match exec command or a busy machine can cause this"
                    ),
                ),
                openssh::RunError::Failed(message) => failed(alias, message),
            })?;
            String::from_utf8(out)
                .map_err(|_| failed(alias, "printed output that is not UTF-8".to_owned()))
        };
        Ok::<_, SshResolveError>((
            call(config.map(Path::as_os_str))?,
            call(Some("none".as_ref()))?,
        ))
    };
    // A user and port go in as flags, so `Match user` and `%r`/`%p` see them; a host reached
    // as a later jump entry, or routed by dbento.toml, has its own ProxyJump switched off.
    let overlay = |no_jump: bool, user: Option<&str>, port: Option<u16>| {
        let mut flags: Vec<OsString> = Vec::new();
        if no_jump {
            flags.extend(["-o".into(), "ProxyJump=none".into()]);
        }
        if let Some(user) = user {
            flags.extend(["-l".into(), user.into()]);
        }
        if let Some(port) = port {
            flags.extend(["-p".into(), port.to_string().into()]);
        }
        flags
    };

    let (out, baseline) = outputs(
        alias,
        &overlay(ssh.jump().is_some(), ssh.user(), ssh.port()),
    )?;
    let mut resolved = ssh_g::from_ssh_g(&out, &baseline, conn, ws_dir, home, proxies_run)
        .map_err(|refusal| refused(alias, refusal))?;
    let entries = match ssh.jump() {
        Some(written) => written.to_vec(),
        None => ssh_g::jump_entries(&out, &baseline).map_err(|r| refused(alias, r))?,
    };
    let keepalive = ssh.keepalive();
    let mut hop = |entry: &JumpSpec, honour_own: bool| {
        let hop_alias = entry.host();
        if !openssh::valid_alias(hop_alias) {
            return Err(SshResolveError::BadHost {
                alias: hop_alias.to_owned(),
            });
        }
        let (out, baseline) =
            outputs(hop_alias, &overlay(!honour_own, entry.user(), entry.port()))?;
        let hop = ssh_g::hop_from_ssh_g(&out, &baseline, hop_alias, keepalive, home, proxies_run)
            .map_err(|r| refused(hop_alias, r))?;
        let own = if honour_own {
            ssh_g::jump_entries(&out, &baseline).map_err(|r| refused(hop_alias, r))?
        } else {
            Vec::new()
        };
        Ok((hop, own))
    };
    resolved.jumps = build_chain(
        alias,
        (&resolved.host_name, resolved.port),
        &entries,
        &mut hop,
    )?;

    // Only the first server dialled can be reached through a ProxyCommand: one further along
    // the route, or on a target behind hops, would be silently skipped, so it refuses. Without
    // `proxies_run` none can run at all; the per-host read already refused those, this backs it.
    let construct = if proxies_run {
        "ProxyCommand behind a jump host"
    } else {
        "ProxyCommand"
    };
    let dialled = resolved
        .jumps
        .iter()
        .map(|hop| (&hop.alias, &hop.proxy_command))
        .chain([(&resolved.alias, &resolved.proxy_command)]);
    if let Some((_, (misplaced, _))) = dialled
        .enumerate()
        .find(|(at, (_, command))| command.is_some() && (*at > 0 || !proxies_run))
    {
        return Err(refused(misplaced, ssh_g::Refusal::Unsupported(construct)));
    }
    Ok(resolved)
}

/// One line per declared connection whose ssh identity_file is absolute and outside the home.
pub fn ssh_warnings(ws: &Workspace, home: &SshHome) -> Vec<String> {
    ws.connections()
        .iter()
        .filter_map(|conn| {
            let written = conn.ssh()?.identity_file()?;
            let path = Path::new(written);
            (path.is_absolute() && !path.starts_with(&home.dir)).then(|| {
                format!(
                    "connection `{}`: ssh identity_file `{}` is an absolute path outside the home directory, so it will not resolve on another machine; use a path under ~/ instead",
                    conn.name(),
                    shown(FieldKind::Path, written)
                )
            })
        })
        .collect()
}

/// Whether the host dials through a ProxyCommand; the word `none` switches it off.
fn proxied(params: &HostParams) -> bool {
    params
        .proxy_command
        .as_deref()
        .is_some_and(|command| !command.trim().eq_ignore_ascii_case("none"))
}

/// One IdentityAgent value as OpenSSH reads it; `Err` is the refused construct. A `$NAME`
/// is kept for connect time; any other `$` form is a token dbento cannot expand.
pub(super) fn identity_agent(value: &str, home: &SshHome) -> Result<IdentityAgent, &'static str> {
    const TOKEN: &str = "an IdentityAgent token";
    if value.eq_ignore_ascii_case("none") {
        return Ok(IdentityAgent::Off);
    }
    if value == "SSH_AUTH_SOCK" || value == "$SSH_AUTH_SOCK" {
        return Ok(IdentityAgent::Default);
    }
    if let Some(name) = value.strip_prefix('$') {
        let mut chars = name.chars();
        let leads = chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
        return if leads && chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            Ok(IdentityAgent::Var(name.to_owned()))
        } else {
            Err(TOKEN)
        };
    }
    if value.contains("${") {
        return Err(TOKEN);
    }
    // Both slashes count as rooted on every platform, so a pipe path and a socket path read
    // alike everywhere; `~` and anything relative belong to the SSH home.
    let path = Path::new(value);
    if value.starts_with(['/', '\\']) || path.is_absolute() {
        return Ok(IdentityAgent::Socket(path.to_path_buf()));
    }
    Ok(IdentityAgent::Socket(match value {
        "~" => home.dir.clone(),
        _ => home.dir.join(value.strip_prefix("~/").unwrap_or(value)),
    }))
}

/// A dbento.toml key path: `~/` against the home, relative against the workspace.
pub(super) fn expand_key(written: &str, home: &SshHome, ws_dir: &Path) -> PathBuf {
    if written == "~" {
        return home.dir.clone();
    }
    match written.strip_prefix("~/") {
        Some(rest) => home.dir.join(rest),
        None => ws_dir.join(written),
    }
}

#[cfg(test)]
mod withheld_tests {
    use super::SshResolveError as E;
    use crate::{ConnectionConfig, Workspace};
    use std::path::{Path, PathBuf};

    fn conn(user: &str) -> ConnectionConfig {
        let text = format!(
            "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"{user}\"\nssh = {{ host = \"b\" }}\n"
        );
        let ws = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text);
        ws.unwrap_or_else(|e| panic!("{e}"))
            .declared("c")
            .unwrap_or_else(|| panic!("c is declared"))
            .clone()
    }

    #[test]
    fn no_resolve_error_keeps_its_message() {
        let c = || "u:hunter2@h".to_owned();
        let told = [
            E::Unsupported {
                alias: c(),
                construct: "Match",
                file: c().into(),
                by_ssh: false,
            },
            E::Config {
                path: c().into(),
                line: Some(1),
                keyword: Some(c()),
                message: c(),
            },
            E::OpenSsh {
                alias: c(),
                program: c().into(),
                message: c(),
            },
            E::Jump {
                alias: c(),
                message: c(),
            },
            E::BadHost { alias: c() },
        ];
        for e in told {
            assert_eq!(e.clone().withheld(&conn("app")), e, "nothing is flagged");
            let shown = e.withheld(&conn("app:hunter2"));
            assert_eq!(
                shown.to_string(),
                "the SSH settings could not be read. The error message is withheld, because `user` may hold a password."
            );
            assert!(!format!("{shown:?}").contains("hunter2"), "{shown:?}");
        }
        for e in [E::NoSsh, E::LoginInField { field: "ssh.host" }] {
            assert_eq!(e.clone().withheld(&conn("app:hunter2")), e);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{IdentityAgent, SshHome, SshResolveError, resolve_with_openssh};
    use crate::{ConnectionConfig, Workspace};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    #[expect(
        clippy::unwrap_used,
        reason = "a fixture that cannot be built fails the test"
    )]
    /// A connection tunnelled through the ssh alias `target`.
    fn conn() -> ConnectionConfig {
        let text = "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.c.ssh]\nhost = \"target\"\n";
        Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), text)
            .unwrap()
            .declared("c")
            .unwrap()
            .clone()
    }

    #[expect(
        clippy::unwrap_used,
        reason = "a fixture that cannot be built fails the test"
    )]
    /// A fake ssh that runs `pause` and then prints `ssh -G` output naming the alias as its
    /// host; when `jump` is set, the real (not `-F none`) output for `target` routes via `inner`.
    fn fake_ssh(dir: &Path, pause: &str, jump: bool) -> PathBuf {
        let route = if jump {
            "[ \"$last\" = target ] && [ $none = 0 ] && echo 'proxyjump inner'"
        } else {
            ":"
        };
        let body = format!(
            "#!/bin/sh\n{pause}\nnone=0; prev=\nfor a; do [ \"$prev\" = -F ] && [ \"$a\" = none ] && none=1; prev=$a; last=$a; done\nprintf 'user tester\\nhostname %s\\nport 22\\ncanonicalizehostname false\\nidentityfile ~/.ssh/id_rsa\\nglobalknownhostsfile /etc/ssh/ssh_known_hosts\\nuserknownhostsfile /home/t/.ssh/known_hosts\\nrevokedhostkeys none\\nconnecttimeout none\\n' \"$last\"\n{route}\nexit 0\n"
        );
        let p = dir.join("ssh");
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[expect(
        clippy::unwrap_used,
        reason = "a fixture that cannot be built fails the test"
    )]
    /// `resolve_with_openssh` with `budget` and `proxies_run`, retried a few times while a
    /// sibling test's fork still holds the fresh script open.
    fn resolve_as(
        program: &Path,
        budget: Duration,
        proxies_run: bool,
    ) -> Result<super::ResolvedSsh, SshResolveError> {
        let home_dir = tempfile::tempdir().unwrap();
        let mut home = SshHome::new(home_dir.path(), "tester");
        home.openssh = Some((program.to_path_buf(), None));
        let conn = conn();
        let ssh = conn.ssh().unwrap();
        let once = || {
            resolve_with_openssh(
                &conn,
                ssh,
                Path::new("/w"),
                &home,
                program,
                None,
                budget,
                proxies_run,
            )
        };
        let mut tries = 1;
        loop {
            let r = once();
            let busy = matches!(&r, Err(SshResolveError::OpenSsh { message, .. })
                if message.starts_with("cannot start:") && message.contains("Text file busy"));
            if !busy || tries == 10 {
                return r;
            }
            tries += 1;
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn resolve(program: &Path, budget: Duration) -> Result<super::ResolvedSsh, SshResolveError> {
        resolve_as(program, budget, true)
    }

    #[expect(
        clippy::unwrap_used,
        reason = "a fixture that cannot be built fails the test"
    )]
    /// A [`fake_ssh`] with no pause whose real output for each `(alias, line)` also prints `line`.
    fn fake_ssh_adding(dir: &Path, extra: &[(&str, &str)], jump: bool) -> PathBuf {
        let p = fake_ssh(dir, ":", jump);
        let added: String = extra
            .iter()
            .map(|(alias, line)| {
                format!("[ \"$last\" = {alias} ] && [ $none = 0 ] && echo '{line}'\n")
            })
            .collect();
        let body = std::fs::read_to_string(&p)
            .unwrap()
            .replace("exit 0\n", &format!("{added}exit 0\n"));
        std::fs::write(&p, body).unwrap();
        p
    }

    /// The alias and construct of an Unsupported refusal, else a panic naming what came back.
    fn refused(r: &Result<super::ResolvedSsh, SshResolveError>) -> (String, &'static str) {
        match r {
            Err(SshResolveError::Unsupported {
                alias, construct, ..
            }) => (alias.clone(), *construct),
            other => panic!("expected a refusal: {other:?}"),
        }
    }

    #[test]
    fn without_proxies_the_target_refuses_proxycommand_before_its_percent_token() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_ssh_adding(d.path(), &[("target", "proxycommand nc %h %C")], false);
        let r = resolve_as(&p, Duration::from_secs(5), false);
        assert_eq!(
            refused(&r),
            ("target".to_owned(), "ProxyCommand"),
            "Windows order"
        );
        let r = resolve_as(&p, Duration::from_secs(5), true);
        assert_eq!(
            refused(&r),
            ("target".to_owned(), "a % token"),
            "Unix runs it, so the token refuses"
        );
    }

    #[test]
    fn without_proxies_a_hop_refuses_proxycommand_before_its_identityfile_token() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_ssh_adding(
            d.path(),
            &[
                ("inner", "proxycommand nc %h %p"),
                ("inner", "identityfile ~/.ssh/k%C"),
            ],
            true,
        );
        let r = resolve_as(&p, Duration::from_secs(5), false);
        assert_eq!(
            refused(&r),
            ("inner".to_owned(), "ProxyCommand"),
            "Windows order"
        );
        let r = resolve_as(&p, Duration::from_secs(5), true);
        assert_eq!(refused(&r), ("inner".to_owned(), "a % token"), "Unix order");
    }

    #[test]
    fn without_proxies_a_first_hop_proxycommand_refuses_where_unix_takes_it() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_ssh_adding(d.path(), &[("inner", "proxycommand nc %h %p")], true);
        let r = resolve_as(&p, Duration::from_secs(5), false);
        assert_eq!(refused(&r), ("inner".to_owned(), "ProxyCommand"), "Windows");
        let r = resolve_as(&p, Duration::from_secs(5), true).unwrap();
        assert_eq!(
            r.jumps[0].proxy_command.as_deref(),
            Some("nc inner 22"),
            "Unix dials the first hop through it"
        );
    }

    #[test]
    fn the_budget_covers_every_call_of_a_jump_chain() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_ssh(d.path(), "sleep 0.4", true);
        let start = Instant::now();
        let r = resolve(&p, Duration::from_secs(1));
        assert!(
            matches!(&r, Err(SshResolveError::OpenSsh { message, .. }) if message.contains("did not finish within 1s")),
            "four 0.4s calls overrun a 1s budget: {r:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stopped near the budget: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_failing_ssh_names_its_full_path_in_the_error() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_ssh(d.path(), "echo boom >&2; exit 255", false);
        let e = resolve(&p, Duration::from_secs(5)).unwrap_err();
        assert!(
            matches!(e, SshResolveError::OpenSsh { .. }),
            "a failing ssh is an OpenSsh error: {e:?}"
        );
        let shown = e.to_string();
        assert!(
            shown.contains(&format!("{} -G failed", p.display())),
            "the trace names the ssh that ran: {shown}"
        );
    }

    #[test]
    fn a_shared_budget_leaves_a_normal_resolve_alone() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_ssh(d.path(), "sleep 0.4", false);
        let r = resolve(&p, Duration::from_secs(3)).unwrap();
        assert_eq!(r.host_name, "target", "the two calls fit the budget");
        assert!(r.jumps.is_empty(), "a direct route");
    }

    #[test]
    fn a_hung_match_exec_is_stopped_at_the_budget_with_a_plain_reason() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_ssh(d.path(), "sleep 30", false);
        let start = Instant::now();
        let r = resolve(&p, Duration::from_millis(300));
        let Err(SshResolveError::OpenSsh { message, .. }) = &r else {
            panic!("a hung ssh is an OpenSsh error: {r:?}");
        };
        assert!(
            message.contains("Match exec") && message.contains("share"),
            "{message}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "stopped at the budget: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_hop_and_its_target_keep_their_own_identity_keys() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_ssh_adding(
            d.path(),
            &[
                ("target", "identityagent /run/target.sock"),
                ("target", "identitiesonly yes"),
                ("inner", "identityagent none"),
                ("inner", "certificatefile /c/inner-cert.pub"),
            ],
            true,
        );
        let r = resolve(&p, Duration::from_secs(5)).unwrap();
        assert_eq!(
            r.identity_agent,
            IdentityAgent::Socket(PathBuf::from("/run/target.sock"))
        );
        assert!(r.identities_only);
        assert!(r.certificate_files.is_empty());
        let hop = &r.jumps[0];
        assert_eq!(hop.identity_agent, IdentityAgent::Off);
        assert!(!hop.identities_only);
        assert_eq!(
            hop.certificate_files,
            vec![PathBuf::from("/c/inner-cert.pub")]
        );
    }
}
