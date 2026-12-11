//! Storing the secrets of imported connections in the keychain after `apply`.

use super::plan::Imported;
use crate::{
    ConnectionConfig, JumpSpec, ResolvedSsh, Secret, SecretKey, SecretSource, SecretStore, SshAuth,
    SshHome, Workspace, resolve_ssh, secret_env_var, ssh_key_passphrase_env_var,
    ssh_password_env_var,
};
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

/// Saved passwords read from a source tool, keyed by the source connection id.
#[non_exhaustive]
#[derive(Clone, Default)]
pub struct ImportSecrets {
    by_id: BTreeMap<String, Secret>,
    ssh_by_id: BTreeMap<String, ImportSshSecrets>,
}

impl ImportSecrets {
    pub(crate) fn insert(&mut self, source_id: String, secret: Secret) {
        self.by_id.insert(source_id, secret);
    }

    pub(crate) fn insert_ssh(&mut self, source_id: String, secrets: ImportSshSecrets) {
        self.ssh_by_id.insert(source_id, secrets);
    }

    /// The SSH secrets saved for the source connection `source_id`, if any.
    pub fn ssh(&self, source_id: &str) -> Option<&ImportSshSecrets> {
        self.ssh_by_id.get(source_id)
    }

    /// The source ids that hold SSH secrets, in id order.
    pub fn ssh_ids(&self) -> impl Iterator<Item = &str> {
        self.ssh_by_id.keys().map(String::as_str)
    }

    /// The secret saved for the source connection `source_id`, if any.
    pub fn get(&self, source_id: &str) -> Option<&Secret> {
        self.by_id.get(source_id)
    }

    /// The source ids that hold a secret, in id order.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.by_id.keys().map(String::as_str)
    }

    /// How many secrets are held.
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    /// True when no secret is held.
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

impl fmt::Debug for ImportSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportSecrets")
            .field("ids", &self.ids().collect::<Vec<_>>())
            .field("ssh_ids", &self.ssh_ids().collect::<Vec<_>>())
            .finish()
    }
}

/// The SSH secrets a source saved for one tunnel: its own login and each jump host's.
#[non_exhaustive]
#[derive(Clone, Default)]
pub struct ImportSshSecrets {
    pub(crate) password: Option<Secret>,
    pub(crate) key_passphrase: Option<Secret>,
    /// Each hop as written, in the order the tunnel passes through them.
    pub(crate) jumps: Vec<(JumpSpec, JumpSecrets)>,
}

impl ImportSshSecrets {
    /// The tunnel's saved login password, if any.
    pub fn password(&self) -> Option<&Secret> {
        self.password.as_ref()
    }

    /// The tunnel's saved key passphrase, if any.
    pub fn key_passphrase(&self) -> Option<&Secret> {
        self.key_passphrase.as_ref()
    }

    /// Each jump host as written with its secrets, in hop order.
    pub fn jumps(&self) -> &[(JumpSpec, JumpSecrets)] {
        &self.jumps
    }
}

impl fmt::Debug for ImportSshSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportSshSecrets")
            .field("password", &self.password.is_some())
            .field("key_passphrase", &self.key_passphrase.is_some())
            .field("jumps", &self.jumps)
            .finish()
    }
}

/// The secrets a source saved for one jump host, and whether that hop signs in by password.
#[non_exhaustive]
#[derive(Clone, Default)]
pub struct JumpSecrets {
    pub(crate) password: Option<Secret>,
    pub(crate) key_passphrase: Option<Secret>,
    pub(crate) uses_password: bool,
}

impl JumpSecrets {
    /// The hop's saved password, if any.
    pub fn password(&self) -> Option<&Secret> {
        self.password.as_ref()
    }

    /// The hop's saved key passphrase, if any.
    pub fn key_passphrase(&self) -> Option<&Secret> {
        self.key_passphrase.as_ref()
    }

    /// True when the source signs in to this hop by password.
    pub fn uses_password(&self) -> bool {
        self.uses_password
    }
}

impl fmt::Debug for JumpSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JumpSecrets")
            .field("password", &self.password.is_some())
            .field("key_passphrase", &self.key_passphrase.is_some())
            .field("uses_password", &self.uses_password)
            .finish()
    }
}

/// One SSH secret an imported tunnel needs.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshSecretSlot {
    /// The tunnel's login password.
    Password,
    /// The tunnel's key passphrase.
    KeyPassphrase,
    /// A jump host's password; holds the hop as written.
    JumpPassword(JumpSpec),
    /// A jump host's key passphrase; holds the hop as written.
    JumpKeyPassphrase(JumpSpec),
}

/// The SSH secrets a tunnel needs, tunnel first then each hop in order.
///
/// A password is needed when the auth is `password` or one was saved; a passphrase only when
/// one was saved, since an unencrypted key needs none. Hops follow the same rule.
pub fn ssh_secret_slots(
    auth: Option<SshAuth>,
    secrets: Option<&ImportSshSecrets>,
) -> Vec<SshSecretSlot> {
    let mut slots = Vec::new();
    if auth == Some(SshAuth::Password) || secrets.is_some_and(|s| s.password.is_some()) {
        slots.push(SshSecretSlot::Password);
    }
    if secrets.is_some_and(|s| s.key_passphrase.is_some()) {
        slots.push(SshSecretSlot::KeyPassphrase);
    }
    for (hop, js) in secrets.map_or(&[][..], |s| s.jumps.as_slice()) {
        if js.uses_password || js.password.is_some() {
            slots.push(SshSecretSlot::JumpPassword(hop.clone()));
        }
        if js.key_passphrase.is_some() {
            slots.push(SshSecretSlot::JumpKeyPassphrase(hop.clone()));
        }
    }
    slots
}

/// What happened to one imported connection's secret.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretOutcome {
    /// The saved password was written to the keychain.
    Stored,
    /// A keychain entry or a `DBENTO_SECRET_<NAME>` variable already supplies it.
    Present,
    /// Reading or writing the keychain failed; holds the error text.
    Failed(String),
    /// The source saved no password, so the user must supply one.
    Missing,
}

/// The secret outcome of every imported keychain Postgres connection, in import order.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredSecrets {
    outcomes: Vec<(String, SecretOutcome)>,
}

impl StoredSecrets {
    /// Each connection's final name with its outcome.
    pub fn outcomes(&self) -> &[(String, SecretOutcome)] {
        &self.outcomes
    }

    /// Names whose secret was stored.
    pub fn stored(&self) -> Vec<&str> {
        self.names(|o| *o == SecretOutcome::Stored)
    }

    /// Names whose secret was already supplied.
    pub fn present(&self) -> Vec<&str> {
        self.names(|o| *o == SecretOutcome::Present)
    }

    /// Names whose keychain call failed, with the error text.
    pub fn failed(&self) -> Vec<(&str, &str)> {
        self.outcomes
            .iter()
            .filter_map(|(n, o)| match o {
                SecretOutcome::Failed(e) => Some((n.as_str(), e.as_str())),
                SecretOutcome::Stored | SecretOutcome::Present | SecretOutcome::Missing => None,
            })
            .collect()
    }

    /// Names that still need a secret from the user: failed and missing, in order.
    pub fn needs_secret(&self) -> Vec<&str> {
        self.names(|o| matches!(o, SecretOutcome::Failed(_) | SecretOutcome::Missing))
    }

    fn names(&self, keep: impl Fn(&SecretOutcome) -> bool) -> Vec<&str> {
        self.outcomes
            .iter()
            .filter(|(_, o)| keep(o))
            .map(|(n, _)| n.as_str())
            .collect()
    }
}

/// Stores each imported keychain Postgres connection's secret after `apply`; never errors.
///
/// An added connection gets its saved secret; an unchanged one only fills an empty entry, so a
/// secret the user set (keychain or `env`) is never replaced. Failures are reported per name.
pub fn store_secrets(
    ws_dir: &Path,
    imported: &[Imported],
    secrets: &ImportSecrets,
    store: &dyn SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
) -> StoredSecrets {
    let ws = match Workspace::open(ws_dir) {
        Ok(ws) => ws,
        Err(e) => {
            // Without the workspace no key can be built, so every secret on hand is lost.
            let text = e.to_string();
            let outcomes = imported
                .iter()
                .filter(|i| secrets.get(i.source_id()).is_some())
                .map(|i| (i.name().to_owned(), SecretOutcome::Failed(text.clone())))
                .collect();
            return StoredSecrets { outcomes };
        }
    };

    let mut outcomes = Vec::new();
    for i in imported {
        let Some(conn) = ws.declared(i.name()) else {
            continue;
        };
        if !conn.engine().capabilities().password || *conn.secret_source() != SecretSource::Keychain
        {
            continue;
        }
        let key = match crate::bound_secret_target(&ws, i.name()) {
            Ok(Some(key)) => key,
            Ok(None) => continue,
            // An unreadable tls_ca leaves no key to store under; a saved secret is reported lost.
            Err(e) => {
                let outcome = match secrets.get(i.source_id()) {
                    Some(_) => SecretOutcome::Failed(e.to_string()),
                    None => SecretOutcome::Missing,
                };
                outcomes.push((i.name().to_owned(), outcome));
                continue;
            }
        };
        let secret = secrets.get(i.source_id());
        let set = |s: &Secret| match store.set(&key, s) {
            Ok(()) => SecretOutcome::Stored,
            Err(e) => SecretOutcome::Failed(e.to_string()),
        };
        let outcome = if i.added() {
            secret.map_or(SecretOutcome::Missing, set)
        } else if env(&secret_env_var(i.name())).is_some() {
            // resolve_secret reads the keychain first, so storing here would shadow the variable.
            SecretOutcome::Present
        } else {
            match store.get(&key) {
                Ok(Some(_)) => SecretOutcome::Present,
                Ok(None) => secret.map_or(SecretOutcome::Missing, set),
                Err(e) => match secret {
                    Some(_) => SecretOutcome::Failed(e.to_string()),
                    None => SecretOutcome::Missing,
                },
            }
        };
        outcomes.push((i.name().to_owned(), outcome));
    }
    StoredSecrets { outcomes }
}

/// The outcome of every SSH secret slot of every imported tunnel, in import then slot order.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredSshSecrets {
    outcomes: Vec<(String, SshSecretSlot, SecretOutcome)>,
}

impl StoredSshSecrets {
    /// Each connection's final name with one slot and its outcome.
    pub fn outcomes(&self) -> &[(String, SshSecretSlot, SecretOutcome)] {
        &self.outcomes
    }

    /// Slots whose saved secret was stored.
    pub fn stored(&self) -> Vec<(&str, &SshSecretSlot)> {
        self.slots(|o| *o == SecretOutcome::Stored)
    }

    /// Slots a keychain entry or variable already supplies.
    pub fn present(&self) -> Vec<(&str, &SshSecretSlot)> {
        self.slots(|o| *o == SecretOutcome::Present)
    }

    /// Slots that still need a secret from the user: failed and missing, in order.
    pub fn needs_secret(&self) -> Vec<(&str, &SshSecretSlot)> {
        self.slots(|o| matches!(o, SecretOutcome::Failed(_) | SecretOutcome::Missing))
    }

    /// Slots that failed, with the error text.
    pub fn failed(&self) -> Vec<(&str, &SshSecretSlot, &str)> {
        self.outcomes
            .iter()
            .filter_map(|(n, slot, o)| match o {
                SecretOutcome::Failed(e) => Some((n.as_str(), slot, e.as_str())),
                SecretOutcome::Stored | SecretOutcome::Present | SecretOutcome::Missing => None,
            })
            .collect()
    }

    fn slots(&self, keep: impl Fn(&SecretOutcome) -> bool) -> Vec<(&str, &SshSecretSlot)> {
        self.outcomes
            .iter()
            .filter(|(_, _, o)| keep(o))
            .map(|(n, slot, _)| (n.as_str(), slot))
            .collect()
    }
}

/// Stores each imported tunnel's SSH secrets after `apply`, under the login `resolve_ssh`
/// gives with `home`; never errors and never replaces a secret already supplied.
///
/// Without a home, or when the tunnel cannot be resolved, every slot fails: the login as
/// written may not be the one dialled, so nothing is stored under it.
pub fn store_ssh_secrets(
    ws_dir: &Path,
    imported: &[Imported],
    secrets: &ImportSecrets,
    home: Option<&SshHome>,
    store: &dyn SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
) -> StoredSshSecrets {
    let opened = Workspace::open(ws_dir);
    let mut outcomes = Vec::new();
    for i in imported {
        let saved = secrets.ssh(i.source_id());
        let name = i.name().to_owned();
        let ws = match &opened {
            Ok(ws) => ws,
            Err(e) => {
                // Without the workspace the auth is unknown, so only saved secrets are reported.
                for slot in ssh_secret_slots(None, saved) {
                    outcomes.push((name.clone(), slot, SecretOutcome::Failed(e.to_string())));
                }
                continue;
            }
        };
        let Some(conn) = ws.declared(i.name()) else {
            continue;
        };
        let Some(ssh) = conn.ssh() else {
            continue;
        };
        let slots = ssh_secret_slots(ssh.auth(), saved);
        if slots.is_empty() {
            continue;
        }
        let resolved = match home {
            Some(home) => resolve_ssh(conn, ws_dir, home).map_err(|e| e.to_string()),
            None => Err("no home directory to resolve the ssh login from".to_owned()),
        };
        for slot in slots {
            let outcome = match &resolved {
                Ok(r) => store_ssh_slot(ws, conn, r, &slot, saved, store, env),
                Err(e) => SecretOutcome::Failed(e.clone()),
            };
            outcomes.push((name.clone(), slot, outcome));
        }
    }
    StoredSshSecrets { outcomes }
}

/// One slot: an entry or (tunnel slots only) a variable already there wins; else the saved
/// value is stored. A failed read never leads to a write.
fn store_ssh_slot(
    ws: &Workspace,
    conn: &ConnectionConfig,
    resolved: &ResolvedSsh,
    slot: &SshSecretSlot,
    saved: Option<&ImportSshSecrets>,
    store: &dyn SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
) -> SecretOutcome {
    let name = conn.name();
    let owner = conn.secret_owner();
    let (key, variable, value): (Option<SecretKey>, Option<String>, Option<&Secret>) = match slot {
        SshSecretSlot::Password => (
            ws.ssh_password_target(name, &resolved.login()),
            Some(ssh_password_env_var(owner)),
            saved.and_then(|s| s.password.as_ref()),
        ),
        SshSecretSlot::KeyPassphrase => (
            ws.ssh_key_passphrase_target(name),
            Some(ssh_key_passphrase_env_var(owner)),
            saved.and_then(|s| s.key_passphrase.as_ref()),
        ),
        SshSecretSlot::JumpPassword(hop) | SshSecretSlot::JumpKeyPassphrase(hop) => {
            let Some(login) = resolved_hop_login(resolved, hop) else {
                return SecretOutcome::Failed(format!(
                    "jump host `{}` does not match exactly one resolved hop",
                    hop.host()
                ));
            };
            let js = saved
                .and_then(|s| s.jumps.iter().find(|(h, _)| h == hop))
                .map(|(_, js)| js);
            if matches!(slot, SshSecretSlot::JumpPassword(_)) {
                (
                    ws.ssh_jump_password_target(name, &login),
                    None,
                    js.and_then(|j| j.password.as_ref()),
                )
            } else {
                (
                    ws.ssh_jump_key_passphrase_target(name, &login),
                    None,
                    js.and_then(|j| j.key_passphrase.as_ref()),
                )
            }
        }
    };
    let Some(key) = key else {
        return SecretOutcome::Failed(format!("`{name}` is not declared in dbento.toml"));
    };
    if variable.is_some_and(|v| env(&v).is_some()) {
        return SecretOutcome::Present;
    }
    match store.get(&key) {
        Ok(Some(_)) => SecretOutcome::Present,
        Ok(None) => value.map_or(SecretOutcome::Missing, |s| match store.set(&key, s) {
            Ok(()) => SecretOutcome::Stored,
            Err(e) => SecretOutcome::Failed(e.to_string()),
        }),
        Err(e) => value.map_or(SecretOutcome::Missing, |_| {
            SecretOutcome::Failed(e.to_string())
        }),
    }
}

/// The login of the one resolved hop whose alias is the written host and whose user and port
/// equal the written ones where written; a `ProxyJump` hop ssh config prepends never matches.
fn resolved_hop_login(resolved: &ResolvedSsh, hop: &JumpSpec) -> Option<String> {
    let mut found = resolved.jumps.iter().filter(|h| {
        h.alias == hop.host()
            && hop.user().is_none_or(|u| u == h.user)
            && hop.port().is_none_or(|p| p == h.port)
    });
    match (found.next(), found.next()) {
        (Some(h), None) => Some(h.login()),
        (Some(_), Some(_)) | (None, _) => None,
    }
}

#[cfg(test)]
mod ssh_tests;
#[cfg(test)]
mod tests;
