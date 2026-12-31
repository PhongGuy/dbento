//! Carries a renamed connection's saved keychain secrets to its new name.
//!
//! The pure pieces: which keychain entries a rename pairs, which of them hold a secret,
//! and the move itself. The shell sequences them after an outside reload.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use dbento_core::{
    ConnectionConfig, RenameMatch, SecretError, SecretKey, SecretRename, SecretStore, SshHome,
    Workspace, adopt_secret, ai_password_env_var, ai_password_move, bind_key_from_disk,
    closed_renames, key_passphrase_env_var, login_shown, proxy_password_env_var,
    proxy_password_move, resolve_ssh, secret_env_var, secret_renames, seen_text,
    ssh_key_passphrase_env_var, ssh_password_env_var,
};

use crate::app::EnvLookup;
use crate::confirm::{Ask, Choice};
use crate::ssh::jump_logins;

/// The keychain entries one rename moves, each as (key under the old name, key under the new).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameKeys {
    /// The password entry pair, when both sides keep a password in the keychain.
    pub password: Option<(SecretKey, SecretKey)>,
    /// The key passphrase entry pair, when both sides have a client key.
    pub passphrase: Option<(SecretKey, SecretKey)>,
    /// The SSH password entry pair, when both sides tunnel and resolve to the same SSH login.
    pub ssh_password: Option<(SecretKey, SecretKey)>,
    /// The SSH key passphrase entry pair, when both sides tunnel.
    pub ssh_passphrase: Option<(SecretKey, SecretKey)>,
    /// The old pinned SSH password entry and why it stays: another login, or the new side does
    /// not resolve.
    pub ssh_password_stays: Option<(SecretKey, String)>,
    /// Each jump host entry pair (password, then passphrase, per hop in the new route's order)
    /// whose login is on both routes; empty without a home or when either side does not resolve.
    pub ssh_jump: Vec<(SecretKey, SecretKey)>,
    /// The proxy password entry pair, when both sides name the same proxy login.
    pub proxy_password: Option<(SecretKey, SecretKey)>,
    /// The AI login password entry pair, when both sides pin the same AI login and server.
    pub ai_password: Option<(SecretKey, SecretKey)>,
}

/// Per slot: whether the old name holds a secret, and whether the new name already does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Held {
    /// The old name holds a password.
    pub password: bool,
    /// The old name holds a key passphrase.
    pub passphrase: bool,
    /// The new name already holds a password.
    pub password_taken: bool,
    /// The new name already holds a key passphrase.
    pub passphrase_taken: bool,
    /// The old name holds an SSH password.
    pub ssh_password: bool,
    /// The new name already holds an SSH password.
    pub ssh_password_taken: bool,
    /// The old name holds an SSH key passphrase.
    pub ssh_passphrase: bool,
    /// The new name already holds an SSH key passphrase.
    pub ssh_passphrase_taken: bool,
    /// The SSH password entry that stays under its old login holds a secret.
    pub ssh_password_left: bool,
    /// Some jump host entry is held under the old name.
    pub ssh_jump: bool,
    /// Every held jump host entry already has a value under the new name.
    pub ssh_jump_taken: bool,
    /// The old name holds a proxy password.
    pub proxy_password: bool,
    /// The new name already holds a proxy password.
    pub proxy_password_taken: bool,
    /// The old name holds an AI login password.
    pub ai_password: bool,
    /// The new name already holds an AI login password.
    pub ai_password_taken: bool,
}

impl Held {
    /// Whether some slot holds a secret under the old name and none under the new.
    pub fn movable(&self) -> bool {
        self.moves().into_iter().any(|(moves, _)| moves)
    }

    /// Per slot in display order: whether the move would carry it, and its name.
    fn moves(&self) -> [(bool, &'static str); 7] {
        [
            (self.password && !self.password_taken, "password"),
            (self.passphrase && !self.passphrase_taken, "key passphrase"),
            (
                self.ssh_password && !self.ssh_password_taken,
                "SSH password",
            ),
            (
                self.ssh_passphrase && !self.ssh_passphrase_taken,
                "SSH key passphrase",
            ),
            (self.ssh_jump && !self.ssh_jump_taken, "jump host secrets"),
            (
                self.proxy_password && !self.proxy_password_taken,
                "proxy password",
            ),
            (
                self.ai_password && !self.ai_password_taken,
                "AI login password",
            ),
        ]
    }
}

/// The key pairs for `r`'s carried slots, taken only from each workspace's declared targets.
/// The SSH password pairs only when both sides resolve against `home` to one login.
pub fn rename_keys(
    old: &Workspace,
    new: &Workspace,
    r: &SecretRename,
    home: Option<&SshHome>,
) -> RenameKeys {
    let both = |a: Option<SecretKey>, b: Option<SecretKey>| a.zip(b);
    let (ssh_password, ssh_password_stays, ssh_jump) = match (r.ssh, home) {
        (true, Some(home)) => {
            let (pair, stays) = ssh_password_keys(old, new, r, home);
            (pair, stays, ssh_jump_keys(old, new, r, home))
        }
        (true, None) | (false, _) => (None, None, Vec::new()),
    };
    RenameKeys {
        password: r
            .password
            .then(|| both(old.secret_target(&r.from), new.secret_target(&r.to)))
            .flatten(),
        passphrase: r
            .passphrase
            .then(|| {
                both(
                    old.key_passphrase_target(&r.from),
                    new.key_passphrase_target(&r.to),
                )
            })
            .flatten(),
        ssh_password,
        ssh_passphrase: r
            .ssh
            .then(|| {
                both(
                    old.ssh_key_passphrase_target(&r.from),
                    new.ssh_key_passphrase_target(&r.to),
                )
            })
            .flatten(),
        ssh_password_stays,
        ssh_jump,
        proxy_password: r
            .proxy
            .then(|| proxy_password_move(old, &r.from, new, &r.to))
            .flatten(),
        ai_password: r
            .ai
            .then(|| ai_password_move(old, &r.from, new, &r.to))
            .flatten(),
    }
}

/// The key pairs of a `Withheld` rename: each key of the new connection, and the same key under
/// the old name. An entry held there was saved for the new connection's own server and account.
/// `ssh_password_stays` is always None, since the old login is not known.
pub fn withheld_keys(new: &Workspace, r: &SecretRename, home: Option<&SshHome>) -> RenameKeys {
    let pair = |to: Option<SecretKey>| to.map(|to| (to.renamed(&r.from), to));
    let slot = |carried: bool, to: Option<SecretKey>| pair(to.filter(|_| carried));
    let conn = new.declared(&r.to).filter(|_| r.ssh);
    let ssh_login = conn
        .zip(home)
        .and_then(|(conn, home)| resolve_ssh(conn, new.dir(), home).ok())
        .map(|ssh| ssh.login());
    let hops = match (r.ssh, home) {
        (true, Some(home)) => jump_logins(new, &r.to, Some(home)).unwrap_or_default(),
        (true, None) | (false, _) => Vec::new(),
    };
    RenameKeys {
        password: slot(r.password, new.secret_target(&r.to)),
        passphrase: slot(r.passphrase, new.key_passphrase_target(&r.to)),
        ssh_password: pair(ssh_login.and_then(|login| new.ssh_password_target(&r.to, &login))),
        ssh_passphrase: slot(r.ssh, new.ssh_key_passphrase_target(&r.to)),
        ssh_password_stays: None,
        ssh_jump: hops
            .iter()
            .flat_map(|login| {
                [
                    new.ssh_jump_password_target(&r.to, login),
                    new.ssh_jump_key_passphrase_target(&r.to, login),
                ]
            })
            .filter_map(pair)
            .collect(),
        proxy_password: slot(r.proxy, new.proxy_password_target(&r.to)),
        ai_password: slot(r.ai, new.ai_password_target(&r.to)),
    }
}

/// The connection list a workspace had before its dbento.toml changed.
#[derive(Clone)]
pub enum OldList {
    /// The one that was installed, with its real values.
    Installed(Arc<Workspace>),
    /// The text a closed folder's session kept, with its logins withheld.
    Stored(String),
}

/// The renames from an [`OldList`], and the old names too alike for a look.
#[derive(Default)]
pub struct Listed {
    /// Each rename with the keychain entries it pairs.
    pub pairs: Vec<(SecretRename, RenameKeys)>,
    /// Old names left out because too many renamed connections look alike, sorted.
    pub crowded: Vec<String>,
}

impl OldList {
    /// This list as a session keeps it; None when it is too long.
    pub fn to_keep(&self) -> Option<String> {
        match self {
            OldList::Installed(ws) => seen_text(ws),
            OldList::Stored(seen) => Some(seen.clone()),
        }
    }

    /// The renames from this list to `new`. Reads `~/.ssh/config`: off the UI thread.
    pub fn renames(&self, new: &Workspace, home: Option<&SshHome>) -> Listed {
        let paired = |old: &Workspace, renames: Vec<SecretRename>| {
            let with_keys = |r: SecretRename| {
                let keys = if matches!(r.matched, RenameMatch::Withheld { .. }) {
                    withheld_keys(new, &r, home)
                } else {
                    rename_keys(old, new, &r, home)
                };
                (r, keys)
            };
            renames.into_iter().map(with_keys).collect()
        };
        match self {
            OldList::Installed(old) => Listed {
                pairs: paired(old, secret_renames(old, new)),
                crowded: Vec::new(),
            },
            OldList::Stored(seen) => closed_renames(seen, new)
                .map(|closed| Listed {
                    pairs: paired(&closed.old, closed.renames),
                    crowded: closed.crowded,
                })
                .unwrap_or_default(),
        }
    }
}

/// `keys` with the password and AI login pairs bound to the CA bytes their `tls_ca` holds now,
/// so the move acts on the entries a connect reads; the other slots carry no CA and pass through.
/// An unreadable CA fails the whole rename rather than moving a half-bound set.
pub fn bind_rename_keys(keys: RenameKeys) -> Result<RenameKeys, SecretError> {
    let bind = |pair: Option<(SecretKey, SecretKey)>| -> Result<_, SecretError> {
        pair.map(|(from, to)| Ok((bind_key_from_disk(&from)?, bind_key_from_disk(&to)?)))
            .transpose()
    };
    Ok(RenameKeys {
        password: bind(keys.password)?,
        ai_password: bind(keys.ai_password)?,
        ..keys
    })
}

/// Hop entries are pinned to their login, so a hop pairs only when its login is on both
/// resolved routes; either side failing to resolve pairs none.
fn ssh_jump_keys(
    old: &Workspace,
    new: &Workspace,
    r: &SecretRename,
    home: &SshHome,
) -> Vec<(SecretKey, SecretKey)> {
    let (Ok(was), Ok(is)) = (
        jump_logins(old, &r.from, Some(home)),
        jump_logins(new, &r.to, Some(home)),
    ) else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    for login in is.iter().filter(|l| was.contains(l)) {
        let password = old
            .ssh_jump_password_target(&r.from, login)
            .zip(new.ssh_jump_password_target(&r.to, login));
        let passphrase = old
            .ssh_jump_key_passphrase_target(&r.from, login)
            .zip(new.ssh_jump_key_passphrase_target(&r.to, login));
        pairs.extend(password.into_iter().chain(passphrase));
    }
    pairs
}

/// The SSH password pair and the staying old entry, as `RenameKeys` holds them.
type SshPasswordKeys = (Option<(SecretKey, SecretKey)>, Option<(SecretKey, String)>);

/// `login` of connection `name` as its workspace may show it.
fn login_in<'a>(ws: &Workspace, name: &str, login: &'a str) -> Cow<'a, str> {
    ws.declared(name)
        .map_or(Cow::Borrowed(login), |conn| login_shown(conn, login))
}

/// The SSH password is pinned to its login, so it pairs only when both sides resolve to the
/// same one; an old login that resolves but has no match on the new side stays, with the reason.
fn ssh_password_keys(
    old: &Workspace,
    new: &Workspace,
    r: &SecretRename,
    home: &SshHome,
) -> SshPasswordKeys {
    let login = |ws: &Workspace, name: &str| {
        ws.declared(name)
            .map(|c| resolve_ssh(c, ws.dir(), home).map(|s| s.login()))
    };
    let Some(Ok(from_login)) = login(old, &r.from) else {
        return (None, None);
    };
    let Some(from) = old.ssh_password_target(&r.from, &from_login) else {
        return (None, None);
    };
    match login(new, &r.to) {
        Some(Ok(to_login)) if to_login == from_login => (
            new.ssh_password_target(&r.to, &to_login)
                .map(|to| (from, to)),
            None,
        ),
        Some(Ok(to_login)) => (
            None,
            Some((
                from,
                format!(
                    "the SSH login changed from {} to {}",
                    login_in(old, &r.from, &from_login),
                    login_in(new, &r.to, &to_login)
                ),
            )),
        ),
        Some(Err(e)) => (None, Some((from, e.to_string()))),
        None => (None, None),
    }
}

/// Reads both names of every carried slot; any failure is returned.
pub fn probe(store: &dyn SecretStore, keys: &RenameKeys) -> Result<Held, SecretError> {
    probe_with(&ReadOnce::new(store), keys)
}

/// Whether entries are held, each read from the keychain at most once, since look-alikes share
/// most of their keys. Keeps no secret, only whether there was one. Once the keychain can't be
/// reached it is left alone, since every read may put up another unlock prompt.
struct ReadOnce<'a> {
    store: &'a dyn SecretStore,
    read: RefCell<Vec<(SecretKey, Result<bool, SecretError>)>>,
    unavailable: RefCell<Option<SecretError>>,
}

impl<'a> ReadOnce<'a> {
    fn new(store: &'a dyn SecretStore) -> Self {
        Self {
            store,
            read: RefCell::default(),
            unavailable: RefCell::default(),
        }
    }

    fn has(&self, key: &SecretKey) -> Result<bool, SecretError> {
        let mut read = self.read.borrow_mut();
        if let Some((_, known)) = read.iter().find(|(k, _)| k == key) {
            return known.clone();
        }
        if let Some(e) = &*self.unavailable.borrow() {
            return Err(e.clone());
        }
        let held = self.store.get(key).map(|found| found.is_some());
        if let Err(e @ SecretError::Unavailable { .. }) = &held {
            *self.unavailable.borrow_mut() = Some(e.clone());
        }
        read.push((key.clone(), held.clone()));
        held
    }
}

/// [`probe`] through the reads made so far.
fn probe_with(entries: &ReadOnce<'_>, keys: &RenameKeys) -> Result<Held, SecretError> {
    let has = |key: &SecretKey| entries.has(key);
    let mut held = Held::default();
    if let Some((from, to)) = &keys.password {
        held.password = has(from)?;
        held.password_taken = has(to)?;
    }
    if let Some((from, to)) = &keys.passphrase {
        held.passphrase = has(from)?;
        held.passphrase_taken = has(to)?;
    }
    if let Some((from, to)) = &keys.ssh_password {
        held.ssh_password = has(from)?;
        held.ssh_password_taken = has(to)?;
    }
    if let Some((from, to)) = &keys.ssh_passphrase {
        held.ssh_passphrase = has(from)?;
        held.ssh_passphrase_taken = has(to)?;
    }
    if let Some((from, to)) = &keys.proxy_password {
        held.proxy_password = has(from)?;
        held.proxy_password_taken = has(to)?;
    }
    if let Some((from, to)) = &keys.ai_password {
        held.ai_password = has(from)?;
        held.ai_password_taken = has(to)?;
    }
    if let Some((left, _)) = &keys.ssh_password_stays {
        held.ssh_password_left = has(left)?;
    }
    // The hop entries act as one slot: it moves when some held entry has a free target.
    let mut free = false;
    for (from, to) in &keys.ssh_jump {
        if has(from)? {
            held.ssh_jump = true;
            free |= !has(to)?;
        }
    }
    held.ssh_jump_taken = held.ssh_jump && !free;
    Ok(held)
}

/// One rename, its bound keys and what the keychain holds of them.
#[derive(Debug)]
pub struct Probed {
    /// The rename.
    pub rename: SecretRename,
    /// Its key pairs, bound to their CA unless `held` is an error.
    pub keys: RenameKeys,
    /// What was found, or why it could not be read.
    pub held: Result<Probe, SecretError>,
}

impl Probed {
    /// Whether the old name may hold something that has not moved.
    pub fn may_move(&self) -> bool {
        self.held.as_ref().map_or(true, |h| h.found.movable())
    }
}

/// What was found, and how it is split: `silent` moves at once, `ask` only on a yes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    /// Everything found under either name.
    pub found: Held,
    /// The slots that move without a question.
    pub silent: Held,
    /// The slots that wait for one.
    pub ask: Held,
}

impl Probe {
    /// Splits `found` by what proves that the entries belong to the new connection.
    fn of(r: &SecretRename, found: Held) -> Probe {
        let none = Held::default();
        let (silent, ask) = match r.matched {
            RenameMatch::Exact => (found, none),
            // Without the password no entry shows that both are the same account.
            RenameMatch::Withheld { login } if r.changed.is_empty() => {
                if login && !found.password {
                    (none, found)
                } else {
                    found.split_unproven()
                }
            }
            RenameMatch::Withheld { .. } | RenameMatch::SameLogin => (none, found),
            _ => (none, found),
        };
        Probe { found, silent, ask }
    }
}

impl Held {
    /// This without the passphrases nothing proves, and those alone. Neither is keyed by a login,
    /// so each needs the password it is used with; every other entry names its own.
    fn split_unproven(self) -> (Held, Held) {
        let (mut proven, mut rest) = (self, Held::default());
        if !self.password {
            rest.passphrase = std::mem::take(&mut proven.passphrase);
            rest.passphrase_taken = std::mem::take(&mut proven.passphrase_taken);
        }
        if !self.ssh_password {
            rest.ssh_passphrase = std::mem::take(&mut proven.ssh_passphrase);
            rest.ssh_passphrase_taken = std::mem::take(&mut proven.ssh_passphrase_taken);
        }
        (proven, rest)
    }
}

/// What one check of the keychain found.
#[derive(Debug)]
pub struct Checked {
    /// The renames to act on.
    pub moves: Vec<Probed>,
    /// Old names that hold secrets some new connection could use, but not known which; sorted.
    pub left: Vec<String>,
    /// The look-alikes whose secrets could not be read.
    pub unchecked: Option<Unchecked>,
    /// Set when the keychain could not be reached: then no move is safe to start, since each
    /// could prompt again, and the other fields are left empty.
    pub waits: Option<Waits>,
}

/// The renames a check could not finish, since the keychain could not be reached.
#[derive(Debug)]
pub struct Waits {
    /// The renames that may still have something to move, in name order.
    pub renames: Vec<SecretRename>,
    /// Why.
    pub why: SecretError,
}

/// Old names, sorted, that may hold secrets, and the first reason they could not be read.
#[derive(Debug)]
pub struct Unchecked {
    /// The old names.
    pub names: Vec<String>,
    /// Why.
    pub why: SecretError,
}

/// Binds each pair's `tls_ca` keys, probes it and settles the ambiguous withheld groups, whose
/// pairs share a name. A pair it can't settle is no move; one that can't be read says so in
/// `held`, or in `unchecked` when it is ambiguous.
pub fn probe_all(store: &dyn SecretStore, pairs: Vec<(SecretRename, RenameKeys)>) -> Checked {
    let entries = ReadOnce::new(store);
    let probed: Vec<Probed> = pairs
        .into_iter()
        .map(|(rename, keys)| {
            let (keys, held) = match bind_rename_keys(keys.clone()) {
                Ok(bound) => {
                    let held = probe_with(&entries, &bound);
                    (bound, held)
                }
                Err(e) => (keys, Err(e)),
            };
            let held = held.map(|found| Probe::of(&rename, found));
            Probed { rename, keys, held }
        })
        .collect();
    if let Some(why) = entries.unavailable.take() {
        let waiting = probed.into_iter().filter(Probed::may_move);
        return Checked {
            moves: Vec::new(),
            left: Vec::new(),
            unchecked: None,
            waits: Some(Waits {
                renames: waiting.map(|p| p.rename).collect(),
                why,
            }),
        };
    }
    let shared = |p: &Probed, other: &Probed| {
        (p.rename.from == other.rename.from) != (p.rename.to == other.rename.to)
    };
    let ambiguous: Vec<bool> = probed
        .iter()
        .map(|p| probed.iter().any(|other| shared(p, other)))
        .collect();
    if !ambiguous.contains(&true) {
        return Checked {
            moves: probed,
            left: Vec::new(),
            unchecked: None,
            waits: None,
        };
    }
    let proven = proven(&entries, &probed);
    let settled: Vec<bool> = (0..probed.len())
        .map(|i| {
            let rival = |j: usize| proven[j] && shared(&probed[i], &probed[j]);
            !ambiguous[i] || (proven[i] && !(0..probed.len()).any(rival))
        })
        .collect();
    let (left, unchecked) = left_behind(&probed, &settled);
    let moves = probed
        .into_iter()
        .zip(settled)
        .filter_map(|(p, settled)| settled.then_some(p))
        .collect();
    Checked {
        moves,
        left,
        unchecked,
        waits: None,
    }
}

/// The old names that hold something a new connection lacks, where neither of the two has a
/// settled rename, and those that may, since they could not be read. A name whose every candidate
/// went to another was removed, not renamed.
fn left_behind(probed: &[Probed], settled: &[bool]) -> (Vec<String>, Option<Unchecked>) {
    let known = |p: &Probed| {
        probed.iter().zip(settled).any(|(other, settled)| {
            *settled && (other.rename.from == p.rename.from || other.rename.to == p.rename.to)
        })
    };
    let holds = |p: &Probed| p.held.as_ref().is_ok_and(|h| h.found.movable());
    let left: BTreeSet<String> = probed
        .iter()
        .filter(|p| holds(p) && !known(p))
        .map(|p| p.rename.from.clone())
        .collect();
    let failed = probed.iter().filter(|p| !known(p));
    let (names, mut errors): (BTreeSet<String>, Vec<SecretError>) = failed
        .filter(|p| !left.contains(&p.rename.from))
        .filter_map(|p| Some((p.rename.from.clone(), p.held.as_ref().err()?.clone())))
        .unzip();
    let unchecked = (!errors.is_empty()).then(|| Unchecked {
        names: names.into_iter().collect(),
        why: errors.swap_remove(0),
    });
    (left.into_iter().collect(), unchecked)
}

/// The notice for old names whose secrets stay because their connections look alike: `left` hold
/// some, `unchecked` could not be read, `crowded` were not looked at. None when there are none.
pub fn left_behind_text(
    left: &[String],
    unchecked: Option<&Unchecked>,
    crowded: &[String],
) -> Option<String> {
    let mut said = Vec::new();
    if !left.is_empty() {
        said.push(format!(
            "Secrets saved for {} stay under the old names: with their logins withheld, the \
             old and new connections look alike, so Dbento can't tell which is which. Save the \
             passwords again for the new connections in Edit connection.",
            some_names(left)
        ));
    }
    if let Some(Unchecked { names, why }) = unchecked {
        let first = if matches!(why, SecretError::TlsCaUnreadable { .. }) {
            " Make the tls_ca file readable first."
        } else {
            ""
        };
        said.push(format!(
            "Dbento couldn't check the secrets saved for {}: {why}.{first} If there were any, \
             save them again for the new connections in Edit connection.",
            some_names(names)
        ));
    }
    if !crowded.is_empty() {
        said.push(format!(
            "Dbento didn't look for secrets saved for {}: too many connections look \
             alike. If there were any, save them again for the new connections in Edit connection.",
            some_names(crowded)
        ));
    }
    (!said.is_empty()).then(|| said.join("\n"))
}

/// `names` in a sentence, the first ten and how many more.
fn some_names(names: &[String]) -> String {
    let (shown, more) = names.split_at(names.len().min(10));
    match (shown, more.len()) {
        ([], _) => String::new(),
        ([one], 0) => one.clone(),
        ([rest @ .., last], 0) => format!("{} and {last}", rest.join(", ")),
        (_, more) => format!("{} and {more} more", shown.join(", ")),
    }
}

/// Per pair, whether an entry that can prove it belongs to it alone: exactly one old name holds
/// the entry and exactly one new connection has its key.
fn proven(read: &ReadOnce<'_>, probed: &[Probed]) -> Vec<bool> {
    let holds = |key: &SecretKey| read.has(key).unwrap_or(false);
    let entries: Vec<Vec<LoginEntry>> = probed
        .iter()
        .map(|p| {
            let entry = |(from, to): &(SecretKey, SecretKey)| LoginEntry {
                // The same key whatever the connection is called.
                key: to.renamed(""),
                held: p.held.is_ok() && holds(from),
            };
            login_pairs(&p.keys).map(entry).collect()
        })
        .collect();
    let alone = |entry: &LoginEntry| {
        let (mut old, mut new) = (BTreeSet::new(), BTreeSet::new());
        for (p, theirs) in probed.iter().zip(&entries) {
            for same in theirs.iter().filter(|e| e.key == entry.key) {
                new.insert(&p.rename.to);
                if same.held {
                    old.insert(&p.rename.from);
                }
            }
        }
        old.len() == 1 && new.len() == 1
    };
    probed
        .iter()
        .zip(&entries)
        .map(|(p, mine)| {
            // Only the database password can tell whose account it is while that is withheld.
            let account = matches!(p.rename.matched, RenameMatch::Withheld { login: true });
            let password = p.keys.password.as_ref().map(|(_, to)| to.renamed(""));
            mine.iter()
                .filter(|e| !account || Some(&e.key) == password.as_ref())
                .any(|e| e.held && alone(e))
        })
        .collect()
}

/// An entry keyed by a login, and whether the pair's old name holds it.
struct LoginEntry {
    key: SecretKey,
    held: bool,
}

/// The pairs of `keys` that are keyed by a login, so all but the two passphrases of key files.
fn login_pairs(keys: &RenameKeys) -> impl Iterator<Item = &(SecretKey, SecretKey)> {
    [
        &keys.password,
        &keys.ssh_password,
        &keys.proxy_password,
        &keys.ai_password,
    ]
    .into_iter()
    .flatten()
    .chain(&keys.ssh_jump)
}

/// Moves each slot `held` marks as present and not taken; a slot that turns out taken or
/// empty by now is left alone.
pub fn adopt_held(
    store: &dyn SecretStore,
    keys: &RenameKeys,
    held: Held,
) -> Result<(), SecretError> {
    let slots = [
        (&keys.password, held.password && !held.password_taken),
        (&keys.passphrase, held.passphrase && !held.passphrase_taken),
        (
            &keys.ssh_password,
            held.ssh_password && !held.ssh_password_taken,
        ),
        (
            &keys.ssh_passphrase,
            held.ssh_passphrase && !held.ssh_passphrase_taken,
        ),
        (
            &keys.proxy_password,
            held.proxy_password && !held.proxy_password_taken,
        ),
        (
            &keys.ai_password,
            held.ai_password && !held.ai_password_taken,
        ),
    ];
    for (pair, wanted) in slots {
        if let (Some((from, to)), true) = (pair, wanted) {
            // TargetTaken and NothingStored both leave the store as it was, which is fine here.
            adopt_secret(store, from, to)?;
        }
    }
    if held.ssh_jump && !held.ssh_jump_taken {
        for (from, to) in &keys.ssh_jump {
            adopt_secret(store, from, to)?;
        }
    }
    Ok(())
}

/// The question for a rename that is not proven, naming the slots of `held`: Keep (0, default and
/// cancel) or Move (1).
pub fn move_ask(r: &SecretRename, held: Held) -> Ask {
    // Name only the slots the move would carry: held under the old name, free under the new.
    let names: Vec<&str> = held
        .moves()
        .into_iter()
        .filter_map(|(moves, name)| moves.then_some(name))
        .collect();
    let what = match names.as_slice() {
        [] => "password".to_owned(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    };
    let withheld = matches!(r.matched, RenameMatch::Withheld { .. });
    let (from, to) = (&r.from, &r.to);
    let why = if withheld && r.changed.is_empty() {
        format!(
            "{from} looks renamed to {to} in dbento.toml, but part of its login is withheld, so \
             Dbento can't tell whether it is the same one."
        )
    } else {
        format!(
            "{from} was renamed to {to} in dbento.toml, and these settings changed too: {}.",
            r.changed.join(", ")
        )
    };
    let may_differ = if withheld && !r.changed.is_empty() {
        " Part of the login is withheld and may differ too."
    } else {
        ""
    };
    let detail = format!(
        "{why} Saved {what} for: {}. Now: {}.{may_differ} Move it only if this is the same login.",
        r.from_target, r.to_target,
    );
    Ask {
        title: format!("Move the saved secret to {}?", r.to).into(),
        detail: Some(detail.into()),
        sql: None,
        language: "text",
        choices: vec![
            Choice {
                id: "rename-secret-keep",
                label: format!("Keep under {}", r.from).into(),
                danger: false,
            },
            Choice {
                id: "rename-secret-move",
                label: "Move".into(),
                danger: false,
            },
        ],
        default: 0,
        cancel: 0,
    }
}

/// The question for `renames` that wait for a keychain which failed with `why`: Not now (0, default
/// and cancel), Try again (1) or Leave it there (2). `late` are renames Try again can't look for,
/// those that go on from a waiting one to its new name among them.
pub fn waits_ask(renames: &[SecretRename], late: &[SecretRename], why: &SecretError) -> Ask {
    // An old name with several candidates is one of the look-alikes, which could be any of them.
    let mut told: Vec<(&str, &str)> = Vec::new();
    for r in renames {
        match told.iter_mut().find(|(from, _)| *from == r.from) {
            Some((_, to)) if *to != r.to => *to = "another name",
            Some(_) => {}
            None => told.push((&r.from, &r.to)),
        }
    }
    let changes: Vec<String> = (told.iter().enumerate())
        .map(|(i, (from, to))| match i {
            0 => format!("{from} was renamed to {to}"),
            _ => format!("{from} to {to}"),
        })
        .collect();
    let stays = match told.as_slice() {
        [(from, _)] => format!("it is still under {from}"),
        _ => "them is still under the old names".to_owned(),
    };
    let mut detail = format!(
        "{} in dbento.toml, but the keychain could not be read, so anything saved for {stays}. \
         Unlock the keychain, then choose Try again. Not now checks again the next time this \
         workspace opens.",
        some_names(&changes)
    );
    let (chained, late): (Vec<_>, Vec<_>) =
        (late.iter()).partition(|r| renames.iter().any(|w| w.to == r.to));
    let now = |list: &[&SecretRename]| {
        let named = list.iter().map(|r| format!("{} (now {})", r.from, r.to));
        some_names(&named.collect::<Vec<_>>())
    };
    match chained.as_slice() {
        [] => {}
        [r] => detail.push_str(&format!(
            " A password saved under {} since then stays there: enter it again for {}.",
            r.from, r.to
        )),
        several => detail.push_str(&format!(
            " A password saved under {} since then stays there: enter it again for the new name.",
            now(several)
        )),
    }
    if !late.is_empty() {
        detail.push_str(&format!(
            " Try again does not look under {}: enter anything saved there again in Edit \
             connection.",
            now(&late)
        ));
    }
    detail.push_str(&format!("\n{why}"));
    let choice = |id, label: &'static str| Choice {
        id,
        label: label.into(),
        danger: false,
    };
    Ask {
        title: "Saved passwords not moved yet".into(),
        detail: Some(detail.into()),
        sql: None,
        language: "text",
        choices: vec![
            choice("rename-waits-later", "Not now"),
            choice("rename-waits-retry", "Try again"),
            choice("rename-waits-leave", "Leave it there"),
        ],
        default: 0,
        cancel: 0,
    }
}

/// The notice for an SSH password that stays under its old login, said only when that entry
/// holds a secret; it names the connections and the reason, never the secret.
pub fn stays_line(r: &SecretRename, keys: &RenameKeys, held: Held) -> Option<String> {
    let (_, why) = keys.ssh_password_stays.as_ref()?;
    held.ssh_password_left.then(|| {
        format!(
            "The SSH password saved for {} stays under its old entry: {why}. Enter it again for {} in Edit connection.",
            r.from, r.to
        )
    })
}

/// Whether `now` still says what was asked: same directory, `to` declared and same_session
/// with `asked`, `from` undeclared.
pub fn still_renamed(
    now: &Workspace,
    dir: &Path,
    r: &SecretRename,
    asked: &ConnectionConfig,
) -> bool {
    now.dir() == dir
        && now.declared(&r.from).is_none()
        && now.declared(&r.to).is_some_and(|c| c.same_session(asked))
}

/// One line per carried slot with nothing under either name in the keychain whose old variable
/// is set and new one is not; only whether a variable is set is read.
pub fn env_lines(r: &SecretRename, held: Held, env: &EnvLookup) -> Vec<String> {
    let set = |var: &str| env(var).is_some();
    let slots = [
        (
            r.password,
            held.password || held.password_taken,
            secret_env_var as fn(&str) -> String,
        ),
        (
            r.passphrase,
            held.passphrase || held.passphrase_taken,
            key_passphrase_env_var,
        ),
        (
            r.ssh,
            held.ssh_password || held.ssh_password_taken || held.ssh_password_left,
            ssh_password_env_var,
        ),
        (
            r.ssh,
            held.ssh_passphrase || held.ssh_passphrase_taken,
            ssh_key_passphrase_env_var,
        ),
        (
            r.proxy,
            held.proxy_password || held.proxy_password_taken,
            proxy_password_env_var,
        ),
        (
            r.ai,
            held.ai_password || held.ai_password_taken,
            ai_password_env_var,
        ),
    ];
    // A SameLogin line repeats the targets, since the user decides whether it is the same login.
    let tail = if r.matched == RenameMatch::Exact {
        String::new()
    } else if matches!(r.matched, RenameMatch::Withheld { .. }) {
        ": part of the login is withheld and may differ; rename it only if this is the same login"
            .to_owned()
    } else {
        format!(
            ": saved for {}, now {} ({} changed); rename it only if this is the same login",
            r.from_target,
            r.to_target,
            r.changed.join(", "),
        )
    };
    slots
        .into_iter()
        .filter(|(carried, in_keychain, _)| *carried && !in_keychain)
        .map(|(_, _, var)| (var(&r.from), var(&r.to)))
        .filter(|(old, new)| set(old) && !set(new))
        .map(|(old, new)| format!("{old} -> {new}{tail}"))
        .collect()
}

/// The one notice per reload listing `lines` after the reason; its only choice is `rename-env-ok`.
pub fn env_notice(lines: &[String]) -> Ask {
    let mut detail = String::from(
        "These secrets come from environment variables, which Dbento cannot rename. \
         Rename them and restart Dbento.",
    );
    for line in lines {
        detail.push('\n');
        detail.push_str(line);
    }
    Ask {
        title: "Rename the environment variables".into(),
        detail: Some(detail.into()),
        sql: None,
        language: "text",
        choices: vec![Choice {
            id: "rename-env-ok",
            label: "OK".into(),
            danger: false,
        }],
        default: 0,
        cancel: 0,
    }
}

/// Why an outside rename's secrets did not move, and what to enter again for `to`: the slots
/// `held` would have moved ("password" alone keeps today's "Enter the password again for
/// {to}."); None (the probe failed) reads as the password alone. An unreadable `tls_ca` asks
/// for the file to be fixed first.
pub fn not_moved_text(e: &SecretError, to: &str, held: Option<Held>) -> String {
    let names: Vec<&str> = held
        .map(|h| {
            h.moves()
                .into_iter()
                .filter_map(|(moves, name)| moves.then_some(name))
                .collect()
        })
        .unwrap_or_default();
    // Retyping cannot help while the CA is unreadable: the new key binds to its bytes.
    let ca_unreadable = matches!(e, SecretError::TlsCaUnreadable { .. });
    let named = match names.as_slice() {
        [] | ["password"] if !ca_unreadable => {
            return format!("{e}. Enter the password again for {to}.");
        }
        [] => "password".to_owned(),
        [only] => (*only).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    };
    if ca_unreadable {
        return format!(
            "{e}. Make the tls_ca file readable, then enter the {named} for {to} again in Edit connection."
        );
    }
    format!("{e}. Enter the {named} for {to} again in Edit connection.")
}
