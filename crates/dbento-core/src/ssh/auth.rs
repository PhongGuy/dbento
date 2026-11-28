//! Signing in to the SSH server once its host key is trusted.

use super::SshEnv;
use crate::secrets::Secret;
use crate::session::ConnectError;
use crate::workspace::{ConnectionConfig, SshAuth};
use russh::MethodSet;
use russh::client::{AuthResult, Handle, Handler};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKey};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// An agent connection over whichever transport the platform offers.
type Agent = AgentClient<Box<dyn AgentStream + Send + Unpin + 'static>>;

/// Who signs in to one SSH server on the route and with what: the target's own login and
/// secrets, or a jump host's login with no password.
pub(crate) struct Login<'a> {
    pub user: &'a str,
    pub host_name: &'a str,
    pub port: u16,
    pub alias: &'a str,
    pub identity_files: &'a [PathBuf],
    pub auth: Option<SshAuth>,
    pub password: Option<&'a Secret>,
    /// The login a stored password is pinned to when it is withheld from this one.
    pub withheld: Option<&'a str>,
    pub passphrase: Option<&'a Secret>,
    /// `(N, M)` for "jump host N of M"; `None` for the target.
    pub hop: Option<(usize, usize)>,
}

impl Login<'_> {
    /// `user@host_name:port`.
    fn login(&self) -> String {
        format!("{}@{}:{}", self.user, self.host_name, self.port)
    }
}

/// Signs in as `login.user`: by the configured method alone, else the agent, then each
/// identity file, then the password. A failure lists every step with its outcome, the
/// secret to set when one would help, and the methods the server still accepts.
pub(crate) async fn authenticate<H: Handler>(
    handle: &mut Handle<H>,
    login: &Login<'_>,
    env: &SshEnv,
    conn: &ConnectionConfig,
) -> Result<(), ConnectError> {
    let order = match (login.hop, login.auth) {
        // A jump host never reaches the password step: the one stored password is the target's.
        (Some(_), _) => vec![SshAuth::Agent, SshAuth::Key],
        (None, Some(only)) => vec![only],
        (None, None) => vec![SshAuth::Agent, SshAuth::Key, SshAuth::Password],
    };
    let mut tries = Tries::new(handle);
    for method in order {
        let signed_in = match method {
            SshAuth::Agent => tries.agent(login, env).await,
            SshAuth::Key => tries.keys(login).await,
            SshAuth::Password => tries.password(login).await,
            _ => false,
        };
        if signed_in {
            return Ok(());
        }
    }
    Err(ConnectError::SshAuth {
        message: tries.failure(login, conn),
    })
}

/// The sign-in attempts so far: each step's outcome, which secret would help, and the
/// server's last word on what it still accepts.
struct Tries<'h, H: Handler> {
    handle: &'h mut Handle<H>,
    steps: Vec<String>,
    remaining: Option<MethodSet>,
    want_password: bool,
    want_passphrase: bool,
    rsa_hash: Option<Option<HashAlg>>,
}

impl<'h, H: Handler> Tries<'h, H> {
    fn new(handle: &'h mut Handle<H>) -> Self {
        Tries {
            handle,
            steps: Vec::new(),
            remaining: None,
            want_password: false,
            want_passphrase: false,
            rsa_hash: None,
        }
    }

    /// Offers the agent's keys, the one matching the first identity file first, so a
    /// crowded agent does not spend the server's tries on strangers.
    async fn agent(&mut self, login: &Login<'_>, env: &SshEnv) -> bool {
        let Some(mut agent) = connect_agent(env).await else {
            self.steps.push("agent: none reachable".to_owned());
            return false;
        };
        let mut keys: Vec<PublicKey> = match agent.request_identities().await {
            Ok(ids) => ids
                .into_iter()
                .filter_map(|id| match id {
                    AgentIdentity::PublicKey { key, .. } => Some(key),
                    AgentIdentity::Certificate { .. } => None,
                })
                .collect(),
            Err(e) => {
                self.steps.push(format!("agent: {e}"));
                return false;
            }
        };
        if let Some(wanted) = login.identity_files.first().and_then(|p| public_half(p)) {
            keys.sort_by_key(|k| k.key_data() != wanted.key_data());
        }
        if keys.is_empty() {
            self.steps.push("agent: holds no keys".to_owned());
            return false;
        }
        let offered = keys.len();
        for key in keys {
            let hash = self.hash_for(&key).await;
            let user = login.user.to_owned();
            match self
                .handle
                .authenticate_publickey_with(user, key, hash, &mut agent)
                .await
            {
                Ok(result) => {
                    if self.outcome(result).is_none() {
                        return true;
                    }
                }
                Err(e) => {
                    self.steps.push(format!("agent: {e}"));
                    return false;
                }
            }
        }
        self.steps.push(format!("agent: {offered} key(s) rejected"));
        false
    }

    /// Tries each identity file in order with the stored passphrase, if any.
    async fn keys(&mut self, login: &Login<'_>) -> bool {
        if login.identity_files.is_empty() {
            self.steps.push("key: no identity file".to_owned());
        }
        let phrase = login.passphrase.map(Secret::expose);
        for path in login.identity_files {
            let shown = path.display();
            if !path.is_file() {
                let note = if unexpanded(path) {
                    " (Dbento does not expand `${VAR}` or `~user`)"
                } else {
                    ""
                };
                self.steps.push(format!("key {shown}: missing{note}"));
                continue;
            }
            let key = match russh::keys::load_secret_key(path, phrase) {
                Ok(key) => key,
                Err(russh::keys::Error::KeyIsEncrypted) => {
                    self.want_passphrase = true;
                    self.steps
                        .push(format!("key {shown}: needs its passphrase"));
                    continue;
                }
                // With a passphrase stored, a key that will not open may be holding a stale one.
                Err(e) if phrase.is_some() => {
                    self.want_passphrase = true;
                    let why = format!("unreadable with the stored passphrase ({e})");
                    self.steps.push(format!("key {shown}: {why}"));
                    continue;
                }
                Err(e) => {
                    self.steps.push(format!("key {shown}: unreadable ({e})"));
                    continue;
                }
            };
            let hash = self.hash_for(key.public_key()).await;
            let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
            match self.handle.authenticate_publickey(login.user, key).await {
                Ok(result) => match self.outcome(result) {
                    None => return true,
                    Some(outcome) => self.steps.push(format!("key {shown}: {outcome}")),
                },
                Err(e) => self.steps.push(format!("key {shown}: {e}")),
            }
        }
        false
    }

    /// Sends the stored password, or records that none is stored or that it belongs to
    /// another login. Only the logins are named in the step; neither is secret.
    async fn password(&mut self, login: &Login<'_>) -> bool {
        // Never sent to a jump host, even if a caller built its view with a password.
        if login.hop.is_some() {
            return false;
        }
        let Some(password) = login.password else {
            self.want_password = true;
            let step = match login.withheld {
                Some(pinned) => format!(
                    "password: stored for {pinned}, not sent to {}",
                    login.login()
                ),
                None => "password: not stored".to_owned(),
            };
            self.steps.push(step);
            return false;
        };
        match self
            .handle
            .authenticate_password(login.user, password.expose())
            .await
        {
            Ok(result) => match self.outcome(result) {
                None => true,
                Some(outcome) => {
                    self.want_password = true;
                    self.steps.push(format!("password: {outcome}"));
                    false
                }
            },
            Err(e) => {
                self.steps.push(format!("password: {e}"));
                false
            }
        }
    }

    /// `None` on success; otherwise the outcome in words, keeping the remaining methods.
    fn outcome(&mut self, result: AuthResult) -> Option<&'static str> {
        match result {
            AuthResult::Success => None,
            AuthResult::Failure {
                remaining_methods,
                partial_success,
            } => {
                self.remaining = Some(remaining_methods);
                Some(if partial_success {
                    "accepted, but the server wants a second method"
                } else {
                    "rejected"
                })
            }
        }
    }

    /// The RSA signature hash the server takes, asked once; other keys need none.
    async fn hash_for(&mut self, key: &PublicKey) -> Option<HashAlg> {
        if !key.algorithm().is_rsa() {
            return None;
        }
        if self.rsa_hash.is_none() {
            let best = self.handle.best_supported_rsa_hash().await;
            self.rsa_hash = Some(best.ok().flatten().flatten());
        }
        self.rsa_hash.flatten()
    }

    /// The failure text: the login and its place on the route, every step, the hint and the
    /// server's methods. A jump host's hint points at its agent and keys, never at the
    /// target's secrets.
    fn failure(&self, login: &Login<'_>, conn: &ConnectionConfig) -> String {
        let place = login
            .hop
            .map(|(n, m)| format!(" (jump host {n} of {m})"))
            .unwrap_or_default();
        let mut text = format!(
            "could not sign in as {}{place}; tried {}",
            login.login(),
            self.steps.join("; ")
        );
        if login.hop.is_some() {
            text.push_str(&format!(
                ". Jump hosts sign in with ssh-agent or their own IdentityFile; add the key to ssh-agent or set IdentityFile for `{}` in ~/.ssh/config",
                login.alias
            ));
        } else {
            let owner = conn.secret_owner();
            for (wanted, flag) in [
                (self.want_password, "--ssh-password"),
                (self.want_passphrase, "--ssh-key-passphrase"),
            ] {
                if wanted {
                    text.push_str(&format!(". Set it with `dbento secret set {owner} {flag}`"));
                }
            }
        }
        if let Some(set) = &self.remaining {
            text.push_str(&format!(". The server accepts {}", methods(set)));
        }
        text
    }
}

/// The ssh-agent: the configured socket on Unix, OpenSSH's pipe then Pageant on Windows.
async fn connect_agent(env: &SshEnv) -> Option<Agent> {
    #[cfg(unix)]
    {
        let socket = env.agent()?;
        AgentClient::connect_uds(socket)
            .await
            .ok()
            .map(AgentClient::dynamic)
    }
    #[cfg(windows)]
    {
        let pipe = env.agent().map_or_else(
            || r"\\.\pipe\openssh-ssh-agent".into(),
            |p| p.as_os_str().to_owned(),
        );
        if let Ok(pipe) = AgentClient::connect_named_pipe(pipe).await {
            return Some(pipe.dynamic());
        }
        AgentClient::connect_pageant()
            .await
            .ok()
            .map(AgentClient::dynamic)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = env;
        None
    }
}

/// An identity file's public key: `<path>.pub`, else the private key's own when it opens
/// without a passphrase.
fn public_half(path: &Path) -> Option<PublicKey> {
    let mut pub_path = path.as_os_str().to_owned();
    pub_path.push(".pub");
    russh::keys::load_public_key(PathBuf::from(pub_path))
        .ok()
        .or_else(|| {
            russh::keys::load_secret_key(path, None)
                .ok()
                .map(|k| k.public_key().clone())
        })
}

/// Whether a key path still holds an OpenSSH `${VAR}` or `~user` that was taken literally.
fn unexpanded(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.contains("${")
        || text
            .split(['/', '\\'])
            .any(|part| part.len() > 1 && part.starts_with('~'))
}

/// The server's remaining methods as a comma list, or a word when there are none.
fn methods(set: &MethodSet) -> String {
    if set.is_empty() {
        return "no other method".to_owned();
    }
    set.iter().map(<&str>::from).collect::<Vec<_>>().join(", ")
}
