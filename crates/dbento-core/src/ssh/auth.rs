//! Signing in to the SSH server once its host key is trusted.

use super::agent_target::{Dial, agent_target, dial_plan};
use super::kbd::{KbdMode, Round, Unanswered, answer_round, kbd_mode};
use super::link::{Budget, unix_now};
use super::prompt::SshPrompter;
use super::{IdentityAgent, SshEnv};
use crate::numtext::civil;
use crate::secrets::Secret;
use crate::session::ConnectError;
use crate::session::withheld::login_shown;
use crate::workspace::{ConnectionConfig, SshAuth};
use russh::client::{AuthResult, Handle, Handler, KeyboardInteractiveAuthResponse};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::ssh_key::certificate::CertType;
use russh::keys::ssh_key::public::KeyData;
use russh::keys::{Certificate, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey};
use russh::{MethodKind, MethodSet};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// An agent connection over whichever transport the platform offers.
type Agent = AgentClient<Box<dyn AgentStream + Send + Unpin + 'static>>;

/// Who signs in to one SSH server on the route and with what: the target's own login and
/// secrets, or a jump host's login with the secrets stored for that login.
pub(crate) struct Login<'a> {
    pub user: &'a str,
    pub host_name: &'a str,
    pub port: u16,
    pub alias: &'a str,
    pub identity_files: &'a [PathBuf],
    /// The agent this host's IdentityAgent names, or none, or the environment's default.
    pub identity_agent: &'a IdentityAgent,
    /// IdentitiesOnly: the agent offers only keys whose public half an identity file names.
    pub identities_only: bool,
    /// CertificateFile: certificates offered with whichever key file or agent key they certify.
    pub certificate_files: &'a [PathBuf],
    pub auth: Option<SshAuth>,
    pub password: Option<&'a Secret>,
    /// The login a stored password is pinned to when it is withheld from this one.
    pub withheld: Option<&'a str>,
    pub passphrase: Option<&'a Secret>,
    /// A jump host's own key passphrase, tried before `passphrase`; `None` for the target.
    pub hop_passphrase: Option<&'a Secret>,
    /// `(N, M)` for "jump host N of M"; `None` for the target.
    pub hop: Option<(usize, usize)>,
    /// Who answers keyboard-interactive questions a stored password cannot.
    pub prompter: Option<&'a SshPrompter>,
    /// The connect budget a person's answering pauses.
    pub budget: Option<&'a Budget>,
}

impl Login<'_> {
    /// `user@host_name:port`.
    fn login(&self) -> String {
        format!("{}@{}:{}", self.user, self.host_name, self.port)
    }
}

/// Signs in as `login.user`: by the configured method alone, else the agent, then each
/// identity file, then the password, then keyboard-interactive where `kbd_mode` allows it.
/// After a partial success a method the server no longer lists is skipped. A failure lists
/// every step with its outcome, the secret to set when one would help, and the methods the
/// server still accepts; an unanswered question ends the sign-in with its own error.
pub(crate) async fn authenticate<H: Handler>(
    handle: &mut Handle<H>,
    login: &Login<'_>,
    env: &SshEnv,
    conn: &ConnectionConfig,
) -> Result<(), ConnectError> {
    let order = match (login.hop, login.auth) {
        // A jump host ignores the target's `auth`; its password is only ever its own.
        (Some(_), _) => vec![SshAuth::Agent, SshAuth::Key, SshAuth::Password],
        (None, Some(only)) => vec![only],
        (None, None) => vec![SshAuth::Agent, SshAuth::Key, SshAuth::Password],
    };
    let mut tries = Tries::new(handle);
    tries.load_certs(login);
    for method in order {
        let kind = match method {
            SshAuth::Password => MethodKind::Password,
            SshAuth::Agent | SshAuth::Key | _ => MethodKind::PublicKey,
        };
        if tries.partial && !accepts(tries.remaining.as_ref(), kind) {
            continue;
        }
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
    tries.unpaired_certs();
    let pinned = login.hop.is_none().then_some(login.auth).flatten();
    let mode = kbd_mode(
        login.hop.is_some(),
        pinned,
        tries.partial,
        tries.remaining.as_ref(),
    );
    if let Some(mode) = mode
        && tries.kbd(login, conn, mode).await?
    {
        return Ok(());
    }
    Err(tries.failure(login, conn))
}

/// The sign-in attempts so far: each step's outcome, which secret would help, and the
/// server's last word on what it still accepts.
struct Tries<'h, H: Handler> {
    handle: &'h mut Handle<H>,
    steps: Vec<String>,
    remaining: Option<MethodSet>,
    want_password: bool,
    want_passphrase: bool,
    /// The server listed `password`, then failed the stored one; it is not auto-filled again.
    password_refused: bool,
    /// Some method was accepted with the server wanting another.
    partial: bool,
    rsa_hash: Option<Option<HashAlg>>,
    /// The encoded certificates handled so far, so one in the agent and beside a file goes once.
    offered: HashSet<Vec<u8>>,
    /// The login's CertificateFile certificates that loaded.
    certs: Vec<CertFile>,
    /// Which phases compared every key they could see against `certs`: the agent, the files.
    looked: (bool, bool),
}

/// A CertificateFile certificate that loaded, and whether some key was paired with it.
struct CertFile {
    shown: String,
    cert: Certificate,
    paired: bool,
    /// The agent holds its key, but IdentitiesOnly keeps that key back.
    fenced: bool,
}

impl<'h, H: Handler> Tries<'h, H> {
    fn new(handle: &'h mut Handle<H>) -> Self {
        Tries {
            handle,
            steps: Vec::new(),
            remaining: None,
            want_password: false,
            want_passphrase: false,
            password_refused: false,
            partial: false,
            rsa_hash: None,
            offered: HashSet::new(),
            certs: Vec::new(),
            looked: (false, false),
        }
    }

    /// Reads each CertificateFile once, recording a step for one that is missing or unreadable.
    fn load_certs(&mut self, login: &Login<'_>) {
        for path in login.certificate_files {
            let shown = key_id_text(&path.display().to_string());
            if !path.is_file() {
                let note = if unexpanded(path) {
                    " (Dbento does not expand `${VAR}` or `~user`)"
                } else {
                    ""
                };
                self.steps
                    .push(format!("certificate {shown}: missing{note}"));
                continue;
            }
            match russh::keys::load_openssh_certificate(path) {
                Ok(cert) => self.certs.push(CertFile {
                    shown,
                    cert,
                    paired: false,
                    fenced: false,
                }),
                Err(e) => self
                    .steps
                    .push(format!("certificate {shown}: unreadable ({e})")),
            }
        }
    }

    /// Offers CertificateFile certificate `at` with the opened `key` and marks it paired.
    async fn offer_cert_file(
        &mut self,
        login: &Login<'_>,
        at: usize,
        key: &Arc<PrivateKey>,
        key_label: &str,
    ) -> bool {
        let Some(file) = self.certs.get_mut(at) else {
            return false;
        };
        file.paired = true;
        let (cert, shown) = (file.cert.clone(), file.shown.clone());
        self.offer_file_cert(login, key, cert, &shown, key_label)
            .await
    }

    /// A certificate nothing paired gets one step once sign-in has tried every key, naming only
    /// the places that were actually searched for its key.
    fn unpaired_certs(&mut self) {
        let tail = unpaired_tail(self.looked);
        for file in self.certs.iter().filter(|f| !f.paired) {
            let tail = if file.fenced {
                "its key is in the agent, but IdentitiesOnly keeps it back"
            } else {
                tail
            };
            self.steps
                .push(format!("certificate {}: {tail}", file.shown));
        }
    }

    /// Offers each unpaired CertificateFile certificate whose key the agent holds plain, before
    /// the agent's own identities; true on sign-in, and on an agent error `Err` with its step.
    async fn agent_certs(
        &mut self,
        login: &Login<'_>,
        agent: &mut Agent,
        ids: &[AgentIdentity],
    ) -> Result<bool, ()> {
        for at in 0..self.certs.len() {
            if self.moved_on() {
                break;
            }
            if self.certs[at].paired || !holds_plain(ids, &self.certs[at].cert) {
                continue;
            }
            self.certs[at].paired = true;
            let (cert, shown) = (self.certs[at].cert.clone(), self.certs[at].shown.clone());
            if !self.first_sight(&cert) {
                continue;
            }
            let own = cert.public_key();
            if let Some(why) = cert_unusable(&cert, own, &shown, unix_now()) {
                self.steps.push(format!("certificate {shown}: {why}"));
                continue;
            }
            let hash = self.hash_for(&PublicKey::new(own.clone(), "")).await;
            let result = self
                .handle
                .authenticate_certificate_with(
                    login.user.to_owned(),
                    cert,
                    hash,
                    &mut PlainKeySigner(agent),
                )
                .await;
            match result {
                Ok(result) => match self.outcome(result) {
                    None => return Ok(true),
                    Some(outcome) => self.steps.push(format!("certificate {shown}: {outcome}")),
                },
                Err(e) => {
                    self.steps.push(format!("certificate {shown}: {e}"));
                    return Err(());
                }
            }
        }
        Ok(false)
    }

    /// Offers the agent's certificates and keys in `agent_order`, so a crowded agent does not
    /// spend the server's tries on strangers. Each certificate gets its own step; plain keys
    /// share one count.
    async fn agent(&mut self, login: &Login<'_>, env: &SshEnv) -> bool {
        // The host's IdentityAgent alone decides which agent is asked; a named one that does
        // not answer ends the phase rather than falling back to the default agent.
        let target = agent_target(login.identity_agent, env.agent(), &|n| env.var(n));
        let plan = match dial_plan(&target, cfg!(windows)) {
            Ok(plan) => plan,
            Err(step) => {
                self.steps.push(step);
                return false;
            }
        };
        let Some(mut agent) = connect_agent(&plan.dials).await else {
            self.steps.push(plan.unreachable);
            return false;
        };
        let ids = match agent.request_identities().await {
            Ok(ids) => ids,
            Err(e) => {
                self.steps.push(format!("agent: {e}"));
                return false;
            }
        };
        if ids.is_empty() {
            self.looked.0 = true;
            self.steps.push("agent: holds no keys".to_owned());
            return false;
        }
        // Every identity file's public half is wanted first, and under IdentitiesOnly it is
        // also the fence: an agent key no file names is never offered.
        let listed: Vec<KeyData> = login
            .identity_files
            .iter()
            .filter_map(|p| public_half(p))
            .map(|k| k.key_data().clone())
            .collect();
        let before = ids.clone();
        let (ids, dropped) = fence(ids, login.identities_only, &listed);
        for file in &mut self.certs {
            file.fenced = holds_plain(&before, &file.cert) && !holds_plain(&ids, &file.cert);
        }
        if dropped > 0 {
            self.steps.push(format!(
                "agent: {dropped} identities not offered (IdentitiesOnly)"
            ));
        }
        // A CertificateFile certificate goes ahead of the agent's own identities, so a crowded
        // agent cannot spend the server's tries before it.
        match self.agent_certs(login, &mut agent, &ids).await {
            Ok(true) => return true,
            Ok(false) => {}
            Err(()) => return false,
        }
        // Only a pairing pass that reached every certificate searched the agent for them.
        self.looked.0 = !self.moved_on();
        let mut plain = 0;
        for id in agent_order(ids, &listed) {
            if self.moved_on() {
                break;
            }
            let user = login.user.to_owned();
            let result = match id {
                AgentIdentity::Certificate { certificate, .. } => {
                    if !self.first_sight(&certificate) {
                        continue;
                    }
                    let src = format!("agent {}", key_id_text(certificate.key_id()));
                    let own = certificate.public_key();
                    if let Some(why) = cert_unusable(&certificate, own, &src, unix_now()) {
                        self.steps.push(format!("certificate {src}: {why}"));
                        continue;
                    }
                    let hash = self.hash_for(&PublicKey::new(own.clone(), "")).await;
                    let result = self
                        .handle
                        .authenticate_certificate_with(user, certificate, hash, &mut agent)
                        .await;
                    match result {
                        Ok(result) => match self.outcome(result) {
                            None => return true,
                            Some(outcome) => {
                                self.steps.push(format!("certificate {src}: {outcome}"));
                                continue;
                            }
                        },
                        Err(e) => Err(e),
                    }
                }
                AgentIdentity::PublicKey { key, .. } => {
                    let hash = self.hash_for(&key).await;
                    self.handle
                        .authenticate_publickey_with(user, key, hash, &mut agent)
                        .await
                }
            };
            match result {
                Ok(result) => match self.outcome(result) {
                    None => return true,
                    Some("rejected") => plain += 1,
                    Some(outcome) => self.steps.push(format!("agent key: {outcome}")),
                },
                Err(e) => {
                    self.steps.push(format!("agent: {e}"));
                    return false;
                }
            }
        }
        if plain > 0 {
            self.steps.push(format!("agent: {plain} key(s) rejected"));
        }
        false
    }

    /// Tries each identity file in order with each stored passphrase: a hop's own first,
    /// then the shared one.
    async fn keys(&mut self, login: &Login<'_>) -> bool {
        if login.identity_files.is_empty() {
            self.steps.push("key: no identity file".to_owned());
        }
        let phrases = passphrases(login.hop_passphrase, login.passphrase);
        let stored = phrases.iter().flatten().count();
        // A key that stays closed may be the one a CertificateFile certifies.
        let mut all_opened = true;
        for path in login.identity_files {
            if self.moved_on() {
                break;
            }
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
            // A public key as IdentityFile names a key the agent signs with; there is no
            // private half here to open.
            if russh::keys::load_public_key(path).is_ok() {
                self.steps.push(format!(
                    "key {shown}: a public key; its private half must be in the agent"
                ));
                continue;
            }
            let key = match open_key(path, &phrases) {
                Ok(key) => key,
                Err(russh::keys::Error::KeyIsEncrypted) => {
                    all_opened = false;
                    self.want_passphrase = true;
                    self.steps
                        .push(format!("key {shown}: needs its passphrase"));
                    continue;
                }
                // With a passphrase stored, a key that will not open may be holding a stale one.
                Err(e) if stored > 0 => {
                    all_opened = false;
                    self.want_passphrase = true;
                    let noun = if stored > 1 {
                        "passphrases"
                    } else {
                        "passphrase"
                    };
                    let why = format!("unreadable with the stored {noun} ({e})");
                    self.steps.push(format!("key {shown}: {why}"));
                    continue;
                }
                Err(e) => {
                    all_opened = false;
                    self.steps.push(format!("key {shown}: unreadable ({e})"));
                    continue;
                }
            };
            let key = Arc::new(key);
            // CertificateFile certificates for this key go first, then the one beside it.
            let label = path.display().to_string();
            let mine = key.public_key().key_data();
            let matching: Vec<usize> = (0..self.certs.len())
                .filter(|&at| self.certs[at].cert.public_key() == mine)
                .collect();
            for at in matching {
                if self.moved_on() {
                    break;
                }
                if self.offer_cert_file(login, at, &key, &label).await {
                    return true;
                }
            }
            if self.moved_on() {
                break;
            }
            if self.cert_beside(login, path, &key).await {
                return true;
            }
            if self.moved_on() {
                break;
            }
            let hash = self.hash_for(key.public_key()).await;
            let key = PrivateKeyWithHashAlg::new(key, hash);
            match self.handle.authenticate_publickey(login.user, key).await {
                Ok(result) => match self.outcome(result) {
                    None => return true,
                    Some(outcome) => self.steps.push(format!("key {shown}: {outcome}")),
                },
                Err(e) => self.steps.push(format!("key {shown}: {e}")),
            }
        }
        self.looked.1 = all_opened && !self.moved_on();
        false
    }

    /// Offers `<path>-cert.pub` with the opened `key`, when that file exists and is usable. A
    /// missing file is silent; any other outcome is a `certificate <file>: ...` step.
    async fn cert_beside(&mut self, login: &Login<'_>, path: &Path, key: &Arc<PrivateKey>) -> bool {
        let mut file = path.as_os_str().to_owned();
        file.push("-cert.pub");
        let file = PathBuf::from(file);
        if !file.exists() {
            return false;
        }
        let shown = file.display();
        let cert = match russh::keys::load_openssh_certificate(&file) {
            Ok(cert) => cert,
            Err(e) => {
                self.steps
                    .push(format!("certificate {shown}: unreadable ({e})"));
                return false;
            }
        };
        let label = path.display().to_string();
        self.offer_file_cert(login, key, cert, &shown.to_string(), &label)
            .await
    }

    /// Offers a certificate read from `shown` with the opened `key` (named `key_label`), unless
    /// it was already offered or is unusable; any outcome but success is a step.
    async fn offer_file_cert(
        &mut self,
        login: &Login<'_>,
        key: &Arc<PrivateKey>,
        cert: Certificate,
        shown: &str,
        key_label: &str,
    ) -> bool {
        if !self.first_sight(&cert) {
            return false;
        }
        let mine = key.public_key().key_data();
        if let Some(why) = cert_unusable(&cert, mine, key_label, unix_now()) {
            self.steps.push(format!("certificate {shown}: {why}"));
            return false;
        }
        let hash = self.hash_for(key.public_key()).await;
        let signer = PrivateKeyWithHashAlg::new(Arc::clone(key), hash);
        let result = self
            .handle
            .authenticate_openssh_cert(login.user, signer, cert)
            .await;
        match result {
            Ok(result) => match self.outcome(result) {
                None => true,
                Some(outcome) => {
                    self.steps.push(format!("certificate {shown}: {outcome}"));
                    false
                }
            },
            Err(e) => {
                self.steps.push(format!("certificate {shown}: {e}"));
                false
            }
        }
    }

    /// Records `cert` as handled in this connect; false when it already was, so its one step
    /// stands. A certificate that will not encode is never deduplicated.
    fn first_sight(&mut self, cert: &Certificate) -> bool {
        cert_bytes(cert).is_none_or(|bytes| self.offered.insert(bytes))
    }

    /// Sends the stored password, or records that none is stored or that it belongs to
    /// another login. Only the logins are named in the step; neither is secret.
    async fn password(&mut self, login: &Login<'_>) -> bool {
        let Some(password) = login.password else {
            // A hop's missing password is only worth naming when the server may take one.
            if login.hop.is_some() {
                if accepts(self.remaining.as_ref(), MethodKind::Password) {
                    self.want_password = true;
                    let step = format!("password: not stored for {}", login.login());
                    self.steps.push(step);
                }
                return false;
            }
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
        let listed = self
            .remaining
            .as_ref()
            .is_some_and(|set| set.contains(&MethodKind::Password));
        match self
            .handle
            .authenticate_password(login.user, password.expose())
            .await
        {
            Ok(result) => {
                // Only a refusal by a server that offered `password` counts against it.
                let refused = listed
                    && matches!(
                        result,
                        AuthResult::Failure {
                            partial_success: false,
                            ..
                        }
                    );
                match self.outcome(result) {
                    None => true,
                    Some(outcome) => {
                        self.want_password = true;
                        self.password_refused |= refused;
                        self.steps.push(format!("password: {outcome}"));
                        false
                    }
                }
            }
            Err(e) => {
                self.steps.push(format!("password: {e}"));
                false
            }
        }
    }

    /// One keyboard-interactive attempt. Ok(true) signed in, Ok(false) a Failure (step recorded,
    /// `remaining` updated); every unanswered round is an Err, so no further method runs.
    async fn kbd(
        &mut self,
        login: &Login<'_>,
        conn: &ConnectionConfig,
        mode: KbdMode,
    ) -> Result<bool, ConnectError> {
        let who = login.login();
        // The person is told where the question comes from, never what a flagged field holds.
        let shown = login_shown(conn, &who);
        let own_budget = Budget::default();
        let round = Round {
            connection: conn.name(),
            login: &shown,
            hop: login.hop,
            mode,
            stored: login.password,
            fill_allowed: login.hop.is_some()
                || matches!(login.auth, None | Some(SshAuth::Password)),
            password_refused: self.password_refused,
            prompter: login.prompter,
            budget: login.budget.unwrap_or(&own_budget),
        };
        let start = self
            .handle
            .authenticate_keyboard_interactive_start(login.user, None::<String>)
            .await;
        let mut reply = match start {
            Ok(reply) => reply,
            Err(e) => {
                self.steps.push(format!("keyboard-interactive: {e}"));
                return Ok(false);
            }
        };
        // Only rounds with questions are numbered, so an empty round never moves the password
        // question off round 1.
        let mut n = 0;
        loop {
            let (name, instructions, prompts) = match reply {
                KeyboardInteractiveAuthResponse::Success => return Ok(true),
                KeyboardInteractiveAuthResponse::Failure {
                    remaining_methods,
                    partial_success,
                } => {
                    let result = AuthResult::Failure {
                        remaining_methods,
                        partial_success,
                    };
                    if let Some(outcome) = self.outcome(result) {
                        self.steps.push(format!("keyboard-interactive: {outcome}"));
                    }
                    return Ok(false);
                }
                KeyboardInteractiveAuthResponse::InfoRequest {
                    name,
                    instructions,
                    prompts,
                } => (name, instructions, prompts),
            };
            let asked: Vec<(&str, bool)> = prompts
                .iter()
                .map(|p| (p.prompt.as_str(), p.echo))
                .collect();
            if !asked.is_empty() {
                n += 1;
            }
            let answers = match answer_round(n, &round, &name, &instructions, &asked).await {
                Ok(answers) => answers,
                Err(why) => return Err(self.unanswered(why, login, conn)),
            };
            let by_person = answers.by_person;
            // Answers go straight to russh and are never kept or logged here.
            let answers = answers
                .secrets
                .iter()
                .map(|a| a.expose().to_owned())
                .collect();
            reply = match self
                .handle
                .authenticate_keyboard_interactive_respond(answers)
                .await
            {
                Ok(reply) => reply,
                // The server stopped waiting while the person answered.
                Err(_) if by_person => {
                    return Err(ConnectError::SshPromptTimedOut {
                        login: who,
                        hop: login.hop,
                    });
                }
                Err(e) => {
                    self.steps.push(format!("keyboard-interactive: {e}"));
                    return Ok(false);
                }
            };
        }
    }

    /// The error for a round nobody answered.
    fn unanswered(
        &mut self,
        why: Unanswered,
        login: &Login<'_>,
        conn: &ConnectionConfig,
    ) -> ConnectError {
        let (login_text, hop) = (login.login(), login.hop);
        let step = match why {
            Unanswered::TooManyQuestions => {
                "keyboard-interactive: the server asked too many questions"
            }
            Unanswered::FillOnly => {
                "keyboard-interactive: the server asks more than the stored password, and auth = \"password\" sends only that"
            }
            Unanswered::NoPrompter => {
                return ConnectError::SshPromptUnavailable {
                    login: login_text,
                    hop,
                    tried: self.steps.join("; "),
                };
            }
            Unanswered::Cancelled => {
                return ConnectError::SshPromptCancelled {
                    login: login_text,
                    hop,
                };
            }
            Unanswered::TimedOut => {
                return ConnectError::SshPromptTimedOut {
                    login: login_text,
                    hop,
                };
            }
        };
        self.steps.push(step.to_owned());
        self.failure(login, conn)
    }

    /// Whether a partial success has left a server that no longer takes keys, so offering
    /// another would only spend one of its tries.
    fn moved_on(&self) -> bool {
        self.partial && !accepts(self.remaining.as_ref(), MethodKind::PublicKey)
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
                self.partial |= partial_success;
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

    /// The failed sign-in. Its text names the login and its place on the route, every step, the
    /// hint and the server's methods. A jump host's hint points at its agent, its keys and its own
    /// `--jump` slots, never at the target's secrets.
    fn failure(&self, login: &Login<'_>, conn: &ConnectionConfig) -> ConnectError {
        let missing = missing_secrets(
            login.hop,
            self.want_password,
            self.want_passphrase,
            self.remaining.as_ref(),
        );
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
                ". Jump hosts sign in with ssh-agent, their own IdentityFile or their own stored password; add the key to ssh-agent or set IdentityFile for `{}` in ~/.ssh/config",
                login.alias
            ));
        }
        for flag in &missing {
            text.push_str(". ");
            text.push_str(&set_with(conn.secret_owner(), login.hop, flag));
        }
        if let Some(set) = &self.remaining {
            text.push_str(&format!(". The server accepts {}", methods(set)));
        }
        ConnectError::SshAuth {
            message: text,
            hop: login.hop,
            missing,
        }
    }
}

/// Why a certificate is not offered, as the tail of a `certificate <src>: ...` step; `None`
/// offers it.
fn cert_unusable(cert: &Certificate, key: &KeyData, key_label: &str, now: u64) -> Option<String> {
    if cert.public_key() != key {
        return Some(format!("belongs to another key than {key_label}"));
    }
    if cert.cert_type() == CertType::Host {
        return Some("is a host certificate; not offered".to_owned());
    }
    if now >= cert.valid_before() {
        return Some(format!(
            "expired {}; not offered",
            utc_text(cert.valid_before())
        ));
    }
    if now < cert.valid_after() {
        let when = utc_text(cert.valid_after());
        return Some(format!(
            "not valid until {when} (check this computer's clock); not offered"
        ));
    }
    None
}

/// The tail of an unpaired CertificateFile's step, given whether the agent and every identity
/// file were searched for its key.
fn unpaired_tail(looked: (bool, bool)) -> &'static str {
    match looked {
        (true, true) => "no private key for it (neither an IdentityFile nor in the agent)",
        (true, false) => "no private key for it in the agent (not every IdentityFile was searched)",
        (false, true) => {
            "no private key for it among the identity files (the agent was not searched)"
        }
        (false, false) => {
            "not offered (neither the agent nor every IdentityFile was searched for its key)"
        }
    }
}

/// Whether `ids` lists `cert`'s key as a plain key.
fn holds_plain(ids: &[AgentIdentity], cert: &Certificate) -> bool {
    ids.iter().any(|id| match id {
        AgentIdentity::PublicKey { key, .. } => key.key_data() == cert.public_key(),
        AgentIdentity::Certificate { .. } => false,
    })
}

/// Signs a certificate sign-in with the plain key the agent holds, as `ssh` does: an agent
/// signs only for the exact key blob it was given.
struct PlainKeySigner<'a>(&'a mut Agent);

impl russh::Signer for PlainKeySigner<'_> {
    type Error = russh::AgentAuthError;

    fn auth_sign(
        &mut self,
        key: &AgentIdentity,
        hash_alg: Option<HashAlg>,
        to_sign: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send {
        let plain = match key {
            AgentIdentity::Certificate { certificate, .. } => {
                AgentIdentity::from(PublicKey::new(certificate.public_key().clone(), ""))
            }
            AgentIdentity::PublicKey { .. } => key.clone(),
        };
        async move {
            self.0
                .sign_request(&plain, hash_alg, to_sign)
                .await
                .map_err(Into::into)
        }
    }
}

/// `YYYY-MM-DD HH:MM:SS UTC` from Unix seconds; `u64::MAX`, OpenSSH's "no end", is "forever".
fn utc_text(secs: u64) -> String {
    if secs == u64::MAX {
        return "forever".to_owned();
    }
    let (year, month, day) = civil((secs / 86_400) as i64);
    let time = secs % 86_400;
    let (h, m, s) = (time / 3600, time % 3600 / 60, time % 60);
    format!("{year:04}-{month:02}-{day:02} {h:02}:{m:02}:{s:02} UTC")
}

/// Offering order: certificates for any `wanted` key, the `wanted` keys, other certificates,
/// other keys; the agent's order is kept within each group.
fn agent_order(mut ids: Vec<AgentIdentity>, wanted: &[KeyData]) -> Vec<AgentIdentity> {
    ids.sort_by_key(|id| match id {
        AgentIdentity::Certificate { certificate, .. } => {
            if wanted.contains(certificate.public_key()) {
                0
            } else {
                2
            }
        }
        AgentIdentity::PublicKey { key, .. } => {
            if wanted.contains(key.key_data()) {
                1
            } else {
                3
            }
        }
    });
    ids
}

/// Under IdentitiesOnly, the agent identities whose key, or whose certificate's key, is in
/// `listed`, and how many were dropped; every identity and 0 otherwise.
fn fence(ids: Vec<AgentIdentity>, only: bool, listed: &[KeyData]) -> (Vec<AgentIdentity>, usize) {
    if !only {
        return (ids, 0);
    }
    let total = ids.len();
    let kept: Vec<AgentIdentity> = ids
        .into_iter()
        .filter(|id| match id {
            AgentIdentity::Certificate { certificate, .. } => {
                listed.contains(certificate.public_key())
            }
            AgentIdentity::PublicKey { key, .. } => listed.contains(key.key_data()),
        })
        .collect();
    let dropped = total - kept.len();
    (kept, dropped)
}

/// A certificate's wire encoding, the identity the offered set compares.
fn cert_bytes(cert: &Certificate) -> Option<Vec<u8>> {
    cert.to_bytes().ok()
}

/// A key id fit for a step: no control or Unicode format (Cf) characters, at most 256 left.
pub(super) fn key_id_text(id: &str) -> String {
    id.chars()
        .filter(|&c| !c.is_control() && !is_format_char(c))
        .take(256)
        .collect()
}

/// Unicode general category Cf (bidi overrides, zero-width marks, tags), as of Unicode 15.
pub(super) fn is_format_char(c: char) -> bool {
    matches!(
        u32::from(c),
        0xAD | 0x600..=0x605
            | 0x61C
            | 0x6DD
            | 0x70F
            | 0x890..=0x891
            | 0x8E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// Whether the server may still take `kind`; unknown methods (no attempt answered) count as yes.
fn accepts(remaining: Option<&MethodSet>, kind: MethodKind) -> bool {
    remaining.is_none_or(|set| set.contains(&kind))
}

/// The `dbento secret set` flags of the wanted secrets, password first. A jump host's counts only
/// while the server may take its method.
fn missing_secrets(
    hop: Option<(usize, usize)>,
    want_password: bool,
    want_passphrase: bool,
    remaining: Option<&MethodSet>,
) -> Vec<&'static str> {
    [
        (want_password, MethodKind::Password, "--ssh-password"),
        (
            want_passphrase,
            MethodKind::PublicKey,
            "--ssh-key-passphrase",
        ),
    ]
    .into_iter()
    .filter(|&(wanted, kind, _)| wanted && (hop.is_none() || accepts(remaining, kind)))
    .map(|(_, _, flag)| flag)
    .collect()
}

/// How to store the secret `flag` names for a sign-in of `owner`, after a text that named it.
fn set_with(owner: &str, hop: Option<(usize, usize)>, flag: &str) -> String {
    format!("Set it with {}", set_command(owner, hop, flag))
}

/// [`set_with`] for a text that did not name the secret.
pub(crate) fn how_to_store(owner: &str, hop: Option<(usize, usize)>, flag: &str) -> String {
    let secret = if flag == "--ssh-password" {
        "SSH password"
    } else {
        "SSH key passphrase"
    };
    format!(
        "To store the {secret}, run {}",
        set_command(owner, hop, flag)
    )
}

/// A jump host's secret has a slot of its own.
fn set_command(owner: &str, hop: Option<(usize, usize)>, flag: &str) -> String {
    match hop {
        Some((n, _)) => format!("`dbento secret set {flag} --jump {n} {owner}`"),
        None => format!("`dbento secret set {owner} {flag}`"),
    }
}

/// The passphrases to try on a key, in order: the hop's own, then the shared one; `[None]`
/// when neither is stored.
fn passphrases<'s>(own: Option<&'s Secret>, shared: Option<&'s Secret>) -> Vec<Option<&'s str>> {
    let stored: Vec<_> = [own, shared]
        .into_iter()
        .flatten()
        .map(|s| Some(s.expose()))
        .collect();
    if stored.is_empty() {
        vec![None]
    } else {
        stored
    }
}

/// Opens a private key with the first passphrase that works, else the last one's error.
fn open_key(path: &Path, phrases: &[Option<&str>]) -> Result<PrivateKey, russh::keys::Error> {
    let mut last = russh::keys::Error::KeyIsEncrypted;
    for &phrase in phrases {
        match russh::keys::load_secret_key(path, phrase) {
            Ok(key) => return Ok(key),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// The first of `dials` that answers, in order. Unix reaches agents only over sockets and
/// Windows only over named pipes and Pageant, so the other platform's dials are skipped.
async fn connect_agent(dials: &[Dial]) -> Option<Agent> {
    for dial in dials {
        match dial {
            #[cfg(unix)]
            Dial::Uds(socket) => {
                if let Ok(agent) = AgentClient::connect_uds(socket).await {
                    return Some(agent.dynamic());
                }
            }
            #[cfg(windows)]
            Dial::Pipe(pipe) => {
                if let Ok(agent) = AgentClient::connect_named_pipe(pipe).await {
                    return Some(agent.dynamic());
                }
            }
            #[cfg(windows)]
            Dial::Pageant => {
                if let Ok(agent) = AgentClient::connect_pageant().await {
                    return Some(agent.dynamic());
                }
            }
            #[cfg(not(unix))]
            Dial::Uds(_) => {}
            #[cfg(not(windows))]
            Dial::Pipe(_) | Dial::Pageant => {}
        }
    }
    None
}

/// An identity file's public key: `<path>.pub`, the file itself as a public key, the clear
/// public section of an OpenSSH private key (encrypted or not), else an unencrypted legacy key.
/// No passphrase is ever tried.
fn public_half(path: &Path) -> Option<PublicKey> {
    let mut pub_path = path.as_os_str().to_owned();
    pub_path.push(".pub");
    russh::keys::load_public_key(PathBuf::from(pub_path))
        .or_else(|_| russh::keys::load_public_key(path))
        .ok()
        .or_else(|| {
            let text = std::fs::read_to_string(path).ok()?;
            PrivateKey::from_openssh(&text)
                .ok()
                .map(|k| k.public_key().clone())
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use russh::MethodKind;

    #[test]
    fn unknown_methods_count_as_accepting() {
        let key_only = MethodSet::from(&[MethodKind::PublicKey][..]);
        assert!(accepts(None, MethodKind::Password));
        assert!(!accepts(Some(&key_only), MethodKind::Password));
        assert!(accepts(Some(&key_only), MethodKind::PublicKey));
    }

    /// What the failure of hop `n` says to set.
    fn hop_hint(
        n: usize,
        owner: &str,
        want_password: bool,
        want_passphrase: bool,
        remaining: Option<&MethodSet>,
    ) -> String {
        let hop = Some((n, n));
        missing_secrets(hop, want_password, want_passphrase, remaining)
            .into_iter()
            .map(|flag| set_with(owner, hop, flag))
            .collect::<Vec<_>>()
            .join(". ")
    }

    #[test]
    fn a_hops_hint_names_its_place_and_never_the_bare_target_flag() {
        let both = hop_hint(2, "db", true, true, None);
        assert!(
            both.contains("`dbento secret set --ssh-password --jump 2 db`"),
            "{both}"
        );
        assert!(
            both.contains("`dbento secret set --ssh-key-passphrase --jump 2 db`"),
            "{both}"
        );
        assert!(!both.contains("set db --ssh"), "{both}");
        let key_only = MethodSet::from(&[MethodKind::PublicKey][..]);
        let hint = hop_hint(1, "db", true, true, Some(&key_only));
        assert!(!hint.contains("--ssh-password"), "{hint}");
        assert!(
            hint.contains("`dbento secret set --ssh-key-passphrase --jump 1 db`"),
            "{hint}"
        );
        let password_only = MethodSet::from(&[MethodKind::Password][..]);
        assert!(
            !hop_hint(1, "db", false, true, Some(&password_only)).contains("--ssh-key-passphrase")
        );
        assert_eq!(hop_hint(1, "db", false, false, None), "");
    }

    #[test]
    fn a_hop_key_tries_its_own_passphrase_then_the_shared_one() {
        let (own, shared) = (Secret::new("own"), Secret::new("shared"));
        assert_eq!(
            passphrases(Some(&own), Some(&shared)),
            [Some("own"), Some("shared")]
        );
        assert_eq!(passphrases(None, Some(&shared)), [Some("shared")]);
        assert_eq!(passphrases(Some(&own), None), [Some("own")]);
        assert_eq!(passphrases(None, None), [None::<&str>]);
    }

    use russh::keys::agent::AgentIdentity;
    use russh::keys::ssh_key::certificate::{Builder, CertType};
    use russh::keys::ssh_key::private::Ed25519Keypair;
    use russh::keys::{Certificate, PrivateKey};

    const T0: u64 = 946_684_800; // 2000-01-01 00:00:00 UTC
    const T1: u64 = 946_771_200; // 2000-01-02 00:00:00 UTC

    fn seeded(n: u8) -> PrivateKey {
        PrivateKey::from(Ed25519Keypair::from_seed(&[n; 32]))
    }

    fn user_cert(subject: &PrivateKey, ca: &PrivateKey, kind: CertType, id: &str) -> Certificate {
        let key = subject.public_key().key_data().clone();
        let mut b = Builder::new(vec![3; 32], key, T0, T1).unwrap();
        b.cert_type(kind).unwrap();
        b.key_id(id).unwrap();
        b.valid_principal("certified").unwrap();
        b.sign(ca).unwrap()
    }

    #[test]
    fn an_unpaired_certificate_names_only_the_places_searched_for_its_key() {
        // The podman tests pin the files-only and nothing-searched wordings.
        assert_eq!(
            unpaired_tail((true, true)),
            "no private key for it (neither an IdentityFile nor in the agent)",
            "both searched"
        );
        assert_eq!(
            unpaired_tail((true, false)),
            "no private key for it in the agent (not every IdentityFile was searched)",
            "only the agent searched"
        );
    }

    #[test]
    fn utc_text_reads_like_a_clock_and_the_end_of_time_is_forever() {
        assert_eq!(utc_text(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_text(T1), "2000-01-02 00:00:00 UTC");
        assert_eq!(utc_text(4_102_444_800 + 3_661), "2100-01-01 01:01:01 UTC");
        assert_eq!(utc_text(u64::MAX), "forever");
    }

    #[test]
    fn a_certificate_is_offered_only_for_its_own_key_while_valid() {
        let (key, other, ca) = (seeded(1), seeded(2), seeded(9));
        let mine = key.public_key().key_data();
        let c = user_cert(&key, &ca, CertType::User, "u");
        assert_eq!(cert_unusable(&c, mine, "/k/id", T0 + 10), None);
        assert_eq!(
            cert_unusable(&c, other.public_key().key_data(), "/k/other", T0 + 10).as_deref(),
            Some("belongs to another key than /k/other")
        );
        let host = user_cert(&key, &ca, CertType::Host, "h");
        assert_eq!(
            cert_unusable(&host, mine, "/k/id", T0 + 10).as_deref(),
            Some("is a host certificate; not offered")
        );
        assert_eq!(
            cert_unusable(&c, mine, "/k/id", T1).as_deref(),
            Some("expired 2000-01-02 00:00:00 UTC; not offered")
        );
        assert_eq!(
            cert_unusable(&c, mine, "/k/id", T0 - 1).as_deref(),
            Some(
                "not valid until 2000-01-01 00:00:00 UTC (check this computer's clock); not offered"
            )
        );
    }

    #[test]
    fn agent_certificates_for_the_wanted_key_come_first_then_its_key() {
        let (wanted, other, ca) = (seeded(1), seeded(2), seeded(9));
        let ids = vec![
            AgentIdentity::from(other.public_key().clone()),
            AgentIdentity::from(user_cert(&other, &ca, CertType::User, "other-cert")),
            AgentIdentity::from(wanted.public_key().clone()),
            AgentIdentity::from(user_cert(&wanted, &ca, CertType::User, "wanted-cert")),
        ];
        let label = |id: &AgentIdentity| match id {
            AgentIdentity::Certificate { certificate, .. } => {
                format!("cert {}", certificate.key_id())
            }
            AgentIdentity::PublicKey { key, .. }
                if key.key_data() == wanted.public_key().key_data() =>
            {
                "key wanted".to_owned()
            }
            AgentIdentity::PublicKey { .. } => "key other".to_owned(),
        };
        let order: Vec<String> =
            agent_order(ids.clone(), &[wanted.public_key().key_data().clone()])
                .iter()
                .map(label)
                .collect();
        assert_eq!(
            order,
            [
                "cert wanted-cert",
                "key wanted",
                "cert other-cert",
                "key other"
            ]
        );
        let order: Vec<String> = agent_order(ids, &[]).iter().map(label).collect();
        assert_eq!(
            order,
            [
                "cert other-cert",
                "cert wanted-cert",
                "key other",
                "key wanted"
            ]
        );
    }

    #[test]
    fn a_key_id_in_a_step_drops_control_and_format_characters() {
        assert_eq!(
            key_id_text("ok\u{1b}[31m\u{202e}id\u{200b}\u{2066}\u{feff}"),
            "ok[31mid"
        );
        assert_eq!(key_id_text("caf\u{e9} \u{1f600}"), "caf\u{e9} \u{1f600}");
        assert_eq!(key_id_text(&"x".repeat(300)).len(), 256);
    }

    #[test]
    fn a_certificate_encodes_to_its_wire_bytes() {
        let c = user_cert(&seeded(1), &seeded(9), CertType::User, "u");
        assert_eq!(cert_bytes(&c), c.to_bytes().ok());
        assert!(cert_bytes(&c).is_some_and(|b| !b.is_empty()));
    }

    fn label(id: &AgentIdentity) -> String {
        match id {
            AgentIdentity::Certificate { certificate, .. } => {
                format!("cert {}", certificate.key_id())
            }
            AgentIdentity::PublicKey { key, .. } => {
                format!("key {}", key.fingerprint(HashAlg::Sha256))
            }
        }
    }

    #[test]
    fn identities_only_keeps_listed_keys_and_their_certificates() {
        let (listed, other, ca) = (seeded(1), seeded(2), seeded(9));
        let ids = vec![
            AgentIdentity::from(other.public_key().clone()),
            AgentIdentity::from(listed.public_key().clone()),
            AgentIdentity::from(user_cert(&listed, &ca, CertType::User, "listed-cert")),
            AgentIdentity::from(user_cert(&other, &ca, CertType::User, "other-cert")),
        ];
        let keep = [listed.public_key().key_data().clone()];
        let (kept, dropped) = fence(ids.clone(), true, &keep);
        let want = [
            format!("key {}", listed.public_key().fingerprint(HashAlg::Sha256)),
            "cert listed-cert".to_owned(),
        ];
        assert_eq!(kept.iter().map(label).collect::<Vec<_>>(), want);
        assert_eq!(dropped, 2);
        let (all, none) = fence(ids.clone(), false, &keep);
        assert_eq!(
            (all.len(), none),
            (4, 0),
            "IdentitiesOnly no keeps everything"
        );
        let (kept, dropped) = fence(ids, true, &[]);
        assert_eq!(
            (kept.len(), dropped),
            (0, 4),
            "an unknown public half matches nothing"
        );
    }

    #[test]
    fn every_listed_key_is_wanted_first() {
        let (a, b, c) = (seeded(1), seeded(2), seeded(3));
        let ids = vec![
            AgentIdentity::from(c.public_key().clone()),
            AgentIdentity::from(b.public_key().clone()),
            AgentIdentity::from(a.public_key().clone()),
        ];
        let wanted = [
            a.public_key().key_data().clone(),
            b.public_key().key_data().clone(),
        ];
        let order: Vec<String> = agent_order(ids, &wanted).iter().map(label).collect();
        let fp = |k: &PrivateKey| format!("key {}", k.public_key().fingerprint(HashAlg::Sha256));
        assert_eq!(
            order,
            [fp(&b), fp(&a), fp(&c)],
            "agent order kept within a group"
        );
    }

    #[test]
    fn the_public_half_comes_from_beside_the_file_itself_or_an_encrypted_keys_clear_section() {
        use russh::keys::ssh_key::{Cipher, Kdf, LineEnding};
        let dir = tempfile::tempdir().unwrap();
        let key = seeded(4);
        let want = Some(key.public_key().key_data().clone());
        let half = |p: &Path| public_half(p).map(|k| k.key_data().clone());
        let openssh_pub = key.public_key().to_openssh().unwrap();
        let beside = dir.path().join("beside");
        std::fs::write(&beside, "not a key").unwrap();
        std::fs::write(dir.path().join("beside.pub"), &openssh_pub).unwrap();
        assert_eq!(half(&beside), want, "<path>.pub");
        let only_pub = dir.path().join("only.pub");
        std::fs::write(&only_pub, &openssh_pub).unwrap();
        assert_eq!(half(&only_pub), want, "the IdentityFile is the public key");
        let locked = key
            .encrypt_with(
                Cipher::Aes256Ctr,
                Kdf::Bcrypt {
                    salt: vec![7; 16],
                    rounds: 4,
                },
                0x0102_0304,
                "pw",
            )
            .unwrap();
        let enc = dir.path().join("enc");
        std::fs::write(&enc, locked.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
        assert_eq!(
            half(&enc),
            want,
            "an encrypted key's public section needs no passphrase"
        );
        let junk = dir.path().join("junk");
        std::fs::write(&junk, "garbage").unwrap();
        assert_eq!(half(&junk), None);
    }
}
