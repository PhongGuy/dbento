//! Connections an outside edit of `dbento.toml` renamed, so their saved secrets can follow.
//!
//! A rename shows up as one declared name vanishing and another appearing; the pair is kept
//! only when the two point at the same login and the pairing is unambiguous.

use crate::{
    ConnectionConfig, Engine, Secret, SecretError, SecretKey, SecretSource, SecretStore, SshHome,
    WITHHELD, Workspace, bind_key_from_disk, login_shown, move_secret, resolve_ssh,
};
use dbento_workspace::withheld_text;
use std::collections::BTreeSet;

/// How closely a renamed connection matches the one it replaced.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameMatch {
    /// Every session setting is the same.
    Exact,
    /// Server and user are the same, but some session settings changed.
    SameLogin,
    /// Part of what makes the two equal is withheld, so they may differ.
    Withheld {
        /// Whether the server or account of the database password is among it.
        login: bool,
    },
}

/// One connection renamed between two versions of a workspace, with its secret slots.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRename {
    /// The old name.
    pub from: String,
    /// The new name.
    pub to: String,
    /// How closely the two connections match.
    pub matched: RenameMatch,
    /// The old connection's display target.
    pub from_target: String,
    /// The new connection's display target.
    pub to_target: String,
    /// The dbento.toml keys that differ; empty when `matched` is `Exact`, and what can be seen
    /// to differ when it is `Withheld`.
    pub changed: Vec<&'static str>,
    /// Both sides keep a password in the keychain.
    pub password: bool,
    /// Both sides have a client key whose passphrase may be saved.
    pub passphrase: bool,
    /// Both sides have an ssh table, so the SSH password and key passphrase may be saved.
    pub ssh: bool,
    /// Both sides keep a proxy with a user, so a proxy password may be saved.
    pub proxy: bool,
    /// Both sides name an AI login, so an AI password may be saved.
    pub ai: bool,
}

/// The keychain connections of `old` that `new` appears to have renamed, sorted by `from`.
pub fn secret_renames(old: &Workspace, new: &Workspace) -> Vec<SecretRename> {
    let pairs = candidates(old, &names(old), new, &names(new), pair);
    let mut renames: Vec<SecretRename> = groups(pairs)
        .into_iter()
        .filter(|group| group.len() == 1)
        .flatten()
        .collect();
    renames.sort_by(|a, b| a.from.cmp(&b.from));
    renames
}

/// The renames between a stored connection list and today's, found on their masked texts.
#[non_exhaustive]
#[derive(Debug)]
pub struct ClosedRenames {
    /// The masked old list, without the connections that no longer validate.
    pub old: Workspace,
    /// The pairs, sorted by `from`, then `to`. A name is in several of them only while all of
    /// those are `Withheld`, since only the keychain can tell them apart.
    pub renames: Vec<SecretRename>,
    /// The old names of the groups left out for having over MAX_LOOK_ALIKES pairs, sorted.
    pub crowded: Vec<String>,
}

/// The most pairs an ambiguous group may have, ten connections on each side: every pair costs
/// keychain reads.
const MAX_LOOK_ALIKES: usize = 100;

/// The renames between the stored list `seen` and `new`, masked on both sides. None when `seen`
/// can't be read.
pub fn closed_renames(seen: &str, new: &Workspace) -> Option<ClosedRenames> {
    let (old, old_names) = masked_list(seen, new)?;
    let (new, new_names) = masked_list(new.source_text(), new)?;
    let pairs = candidates(&old, &old_names, &new, &new_names, masked_pair);
    let withheld = |r: &SecretRename| matches!(r.matched, RenameMatch::Withheld { .. });
    let (crowded, kept): (Vec<_>, Vec<_>) = groups(pairs)
        .into_iter()
        .filter(|group| group.len() == 1 || group.iter().all(withheld))
        .partition(|group| group.len() > MAX_LOOK_ALIKES);
    let crowded: BTreeSet<String> = crowded.into_iter().flatten().map(|r| r.from).collect();
    let mut renames: Vec<SecretRename> = kept.into_iter().flatten().collect();
    renames.sort_by(|a, b| (&a.from, &a.to).cmp(&(&b.from, &b.to)));
    Some(ClosedRenames {
        old,
        renames,
        crowded: crowded.into_iter().collect(),
    })
}

/// `text` masked and read as a list of `current`'s folder, and every name in it. A connection
/// that does not validate is left out of the list alone: were its name to go too, it would look
/// removed or added, and a neighbour could pair with it.
fn masked_list(text: &str, current: &Workspace) -> Option<(Workspace, BTreeSet<String>)> {
    let masked = withheld_text(text)?;
    let mut root: toml::Table = toml::from_str(&masked).ok()?;
    let connections = match root.remove("connections") {
        Some(toml::Value::Table(connections)) => connections,
        _ => toml::Table::new(),
    };
    let names = connections.keys().cloned().collect();
    if let Some(ws) = seen_workspace(&masked, current) {
        return Some((ws, names));
    }
    let with = |connections: toml::Table| {
        let mut root = root.clone();
        root.insert("connections".to_owned(), toml::Value::Table(connections));
        seen_workspace(&toml::to_string(&root).ok()?, current)
    };
    let valid = connections
        .into_iter()
        .filter(|(name, value)| {
            with(toml::Table::from_iter([(name.clone(), value.clone())])).is_some()
        })
        .collect();
    Some((with(valid)?, names))
}

/// The names `ws` declares.
fn names(ws: &Workspace) -> BTreeSet<String> {
    let names = ws.connections().iter().map(|c| c.name().to_owned());
    names.collect()
}

/// Every pair `pair` finds between a connection gone from `new` and one new in it.
fn candidates(
    old: &Workspace,
    old_names: &BTreeSet<String>,
    new: &Workspace,
    new_names: &BTreeSet<String>,
    pair: fn(&ConnectionConfig, &ConnectionConfig) -> Option<SecretRename>,
) -> Vec<SecretRename> {
    let came = vanished(new, old_names);
    vanished(old, new_names)
        .into_iter()
        .flat_map(|a| came.iter().filter_map(move |b| pair(a, b)))
        .collect()
}

/// `pairs` split into groups that share no name. A name claimed by more than one pair, at any
/// match level, is ambiguous, and so is its whole group.
fn groups(pairs: Vec<SecretRename>) -> Vec<Vec<SecretRename>> {
    let mut groups: Vec<Vec<SecretRename>> = Vec::new();
    for pair in pairs {
        let (linked, mut apart): (Vec<_>, Vec<_>) = groups
            .into_iter()
            .partition(|g| g.iter().any(|r| r.from == pair.from || r.to == pair.to));
        let mut group: Vec<SecretRename> = linked.into_iter().flatten().collect();
        group.push(pair);
        apart.push(group);
        groups = apart;
    }
    groups
}

/// The largest snapshot `seen_text` returns, in bytes.
pub const SEEN_TEXT_MAX: usize = 256 * 1024;

/// The text the app keeps as `ws`'s last-seen connection list: its dbento.toml without comments,
/// folders and colours, and with every value that may hold a login withheld. None when that is
/// over SEEN_TEXT_MAX bytes.
pub fn seen_text(ws: &Workspace) -> Option<String> {
    clean_seen(ws.source_text())
}

/// A stored list as [`seen_text`] writes one, whichever version stored it; a clean one comes back
/// as it is. None when it is not TOML or is over SEEN_TEXT_MAX bytes.
pub fn clean_seen(text: &str) -> Option<String> {
    withheld_text(text).filter(|clean| clean.len() <= SEEN_TEXT_MAX)
}

/// `text` validated as an earlier dbento.toml of `current`'s folder, so `secret_renames`
/// can compare it with `current`. None when it does not validate under today's rules.
pub fn seen_workspace(text: &str, current: &Workspace) -> Option<Workspace> {
    let dir = current.dir().to_path_buf();
    let file = dir.join("dbento.toml");
    Workspace::from_text(dir, &file, text).ok()
}

/// Declared connections of `this` whose name is not in `other`, file engines left out.
fn vanished<'a>(this: &'a Workspace, other: &BTreeSet<String>) -> Vec<&'a ConnectionConfig> {
    this.connections()
        .iter()
        .filter(|c| !matches!(c.engine(), Engine::Sqlite | Engine::Duckdb))
        .filter(|c| !other.contains(c.name()))
        .collect()
}

/// The rename `a` to `b`, when both hold a secret slot and they share a login.
fn pair(a: &ConnectionConfig, b: &ConnectionConfig) -> Option<SecretRename> {
    let password = keychain_backed(a) && keychain_backed(b);
    let passphrase = a.tls_key().is_some() && b.tls_key().is_some();
    let ssh = a.ssh().is_some() && b.ssh().is_some();
    let proxy = proxy_login(a).is_some() && proxy_login(b).is_some();
    let ai = a.ai_secret_pin().is_some() && b.ai_secret_pin().is_some();
    if !(password || passphrase || ssh || proxy || ai) {
        return None;
    }
    let (matched, changed) = if a.same_session(b) {
        (RenameMatch::Exact, Vec::new())
    } else if a.same_login(b) {
        (RenameMatch::SameLogin, a.differing_keys(b))
    } else {
        return None;
    };
    Some(SecretRename {
        from: a.name().to_owned(),
        to: b.name().to_owned(),
        matched,
        from_target: a.display_target(),
        to_target: b.display_target(),
        changed,
        password,
        passphrase,
        ssh,
        proxy,
        ai,
    })
}

/// [`pair`] for two masked connections. What both withhold compares equal whatever it was, so
/// such a pair is only a guess.
fn masked_pair(a: &ConnectionConfig, b: &ConnectionConfig) -> Option<SecretRename> {
    let mut rename = pair(a, b)?;
    if a.withheld_fields()
        .any(|key| b.withheld_fields().any(|k| k == key))
    {
        rename.matched = RenameMatch::Withheld {
            login: b.secret_pin().as_str().contains(WITHHELD),
        };
    }
    Some(rename)
}

/// The proxy password's (from, to) entries when `from` became `to` and the proxy login is
/// unchanged; None for the same name, a missing proxy or user, or a changed login.
pub fn proxy_password_move(
    old: &Workspace,
    from: &str,
    new: &Workspace,
    to: &str,
) -> Option<(SecretKey, SecretKey)> {
    proxy_follow(old, from, new, to).moved
}

/// What a saved edit does to a connection's proxy password entry.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyFollow {
    /// (from, to) when the connection was renamed and the proxy login is unchanged.
    pub moved: Option<(SecretKey, SecretKey)>,
    /// Old entries no longer reachable: the login changed, or the proxy or its user went.
    /// Never holds `to`.
    pub drops: Vec<SecretKey>,
    /// Where a typed proxy password goes; None without a proxy user after the edit.
    pub to: Option<SecretKey>,
}

/// How the proxy password entry of `from` in `old` follows the edit that saved it as `to` in
/// `new`: kept under one login, moved on a rename, dropped once its login is gone.
pub fn proxy_follow(old: &Workspace, from: &str, new: &Workspace, to: &str) -> ProxyFollow {
    let was = old.proxy_password_target(from);
    let now = new.proxy_password_target(to);
    let same_login = match (declared(old, from), declared(new, to)) {
        (Some(a), Some(b)) => proxy_login(a).is_some_and(|l| proxy_login(b) == Some(l)),
        _ => false,
    };
    let mut follow = ProxyFollow {
        to: now.clone(),
        ..ProxyFollow::default()
    };
    match (was, now) {
        (Some(was), Some(now)) if was == now => {}
        (Some(was), Some(now)) if same_login => follow.moved = Some((was, now)),
        (Some(was), _) => follow.drops.push(was),
        (None, _) => {}
    }
    follow
}

/// Stores `typed` at `to` (or moves `moved`), then deletes the stale entries; a set always
/// precedes any delete, so a failed write leaves the old entry in place.
pub fn apply_proxy_follow(
    store: &dyn SecretStore,
    f: &ProxyFollow,
    typed: Option<&Secret>,
) -> Result<(), SecretError> {
    if let (Some(secret), Some(to)) = (typed, &f.to) {
        store.set(to, secret)?;
        if let Some((from, _)) = &f.moved {
            store.delete(from)?;
        }
    } else if let Some((from, to)) = &f.moved {
        move_secret(store, from, to)?;
    }
    for stale in &f.drops {
        store.delete(stale)?;
    }
    Ok(())
}

/// The AI password's (from, to) entries when `from` became `to` and its pin is unchanged;
/// None for the same name, no AI login on either side, or a changed pin.
pub fn ai_password_move(
    old: &Workspace,
    from: &str,
    new: &Workspace,
    to: &str,
) -> Option<(SecretKey, SecretKey)> {
    ai_follow(old, from, new, to).moved
}

/// What a saved edit does to a connection's AI password entry.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AiFollow {
    /// (from, to) when the connection was renamed and the AI login's pin is unchanged.
    pub moved: Option<(SecretKey, SecretKey)>,
    /// Old entries no longer reachable: the AI login, server or engine changed, or `ai.user` went.
    pub drops: Vec<SecretKey>,
}

/// How the AI password entry of `from` in `old` follows the edit that saved it as `to` in
/// `new`. The entry is pinned to the AI login and server, so only a rename keeping that pin
/// moves it; any other change leaves it unreachable and drops it.
pub fn ai_follow(old: &Workspace, from: &str, new: &Workspace, to: &str) -> AiFollow {
    let mut follow = AiFollow::default();
    match (old.ai_password_target(from), new.ai_password_target(to)) {
        (Some(was), Some(now)) if was == now => {}
        (Some(was), Some(now)) if was.renamed(now.connection()) == now => {
            follow.moved = Some((was, now));
        }
        (Some(was), _) => follow.drops.push(was),
        (None, _) => {}
    }
    follow
}

/// Moves `f.moved`, then deletes the stale entries; the set precedes any delete, so a failed
/// write leaves the old entry in place. Keys tied to a `tls_ca` are bound to the bytes on disk
/// now; a stale entry whose CA can no longer be read cannot be named, so it is left alone.
pub fn apply_ai_follow(store: &dyn SecretStore, f: &AiFollow) -> Result<(), SecretError> {
    if let Some((from, to)) = &f.moved {
        move_secret(store, &bind_key_from_disk(from)?, &bind_key_from_disk(to)?)?;
    }
    for stale in &f.drops {
        match bind_key_from_disk(stale) {
            Ok(key) => store.delete(&key)?,
            Err(SecretError::TlsCaUnreadable { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The login a proxy password is pinned to; None without a proxy or its user.
fn proxy_login(c: &ConnectionConfig) -> Option<String> {
    c.proxy().and_then(|p| p.login())
}

/// Whether the connection's password lives in the keychain.
pub(crate) fn keychain_backed(c: &ConnectionConfig) -> bool {
    c.engine().capabilities().password && matches!(c.secret_source(), SecretSource::Keychain)
}

/// What `adopt_secret` did.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adopted {
    /// The secret now lives under the new name and the old entry is gone.
    Moved,
    /// The old name held no secret, so nothing was written.
    NothingStored,
    /// The new name already held a secret, so neither entry was touched.
    TargetTaken,
}

/// Moves `from`'s secret to `to` unless `to` already holds one; `from` is deleted only after
/// `to` is written, so a failed delete leaves the secret under both names, never under none.
pub fn adopt_secret(
    store: &dyn SecretStore,
    from: &SecretKey,
    to: &SecretKey,
) -> Result<Adopted, SecretError> {
    // Checking the target first also covers `from == to`: a held secret is never rewritten.
    if store.get(to)?.is_some() {
        return Ok(Adopted::TargetTaken);
    }
    if from == to {
        return Ok(Adopted::NothingStored);
    }
    let Some(secret) = store.get(from)? else {
        return Ok(Adopted::NothingStored);
    };
    store.set(to, &secret)?;
    store.delete(from)?;
    Ok(Adopted::Moved)
}

/// Where `adopt_ssh_secrets` left the pinned SSH password.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshPasswordMove {
    /// Both sides log in as the same `user@host:port`, so the entry followed the rename.
    Moved(Adopted),
    /// The entry stays under the old name; `message` says why and names
    /// `dbento secret set <to> --ssh-password`.
    Kept {
        /// Why the entry stayed, and the command that saves it for the new name.
        message: String,
    },
}

/// What `adopt_ssh_secrets` did with each SSH slot.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshAdopted {
    /// The password, pinned to the resolved login.
    pub password: SshPasswordMove,
    /// The `identity_file` passphrase, which is not pinned.
    pub key_passphrase: Adopted,
}

/// Moves both SSH slots of `r`. The password moves only when both sides resolve (against
/// `home`) to the same login; otherwise it stays and the result says so.
pub fn adopt_ssh_secrets(
    store: &dyn SecretStore,
    old: &Workspace,
    new: &Workspace,
    r: &SecretRename,
    home: &SshHome,
) -> Result<SshAdopted, SecretError> {
    let (Some(from), Some(to)) = (declared(old, &r.from), declared(new, &r.to)) else {
        return Ok(SshAdopted {
            password: kept(r, "the connection is no longer declared"),
            key_passphrase: Adopted::NothingStored,
        });
    };
    let key_passphrase = adopt_secret(
        store,
        &SecretKey::ssh_key_passphrase_for(old, from),
        &SecretKey::ssh_key_passphrase_for(new, to),
    )?;

    // The password is pinned to the login it was saved for, so it follows only when the new
    // name still logs in to the same place; any doubt leaves it where it is.
    let resolve = |ws: &Workspace, conn: &ConnectionConfig| {
        resolve_ssh(conn, ws.dir(), home)
            .map(|resolved| resolved.login())
            .map_err(|e| format!("`{}` does not resolve: {e}", conn.name()))
    };
    let password = match (resolve(old, from), resolve(new, to)) {
        (Ok(was), Ok(now)) if was == now => SshPasswordMove::Moved(adopt_secret(
            store,
            &SecretKey::ssh_password_for(old, from, &was),
            &SecretKey::ssh_password_for(new, to, &now),
        )?),
        (Ok(was), Ok(now)) => kept(
            r,
            &format!(
                "it logged in as {}, `{}` as {}",
                login_shown(from, &was),
                r.to,
                login_shown(to, &now)
            ),
        ),
        (Err(reason), _) | (_, Err(reason)) => kept(r, &reason),
    };
    Ok(SshAdopted {
        password,
        key_passphrase,
    })
}

/// The connection `ws` declares as `name`, derived children left out.
fn declared<'a>(ws: &'a Workspace, name: &str) -> Option<&'a ConnectionConfig> {
    ws.connections().iter().find(|c| c.name() == name)
}

/// The `Kept` result for `r`'s SSH password, with `reason` and the command that sets it anew.
fn kept(r: &SecretRename, reason: &str) -> SshPasswordMove {
    SshPasswordMove::Kept {
        message: format!(
            "the SSH password of `{}` stays under its old entry: {reason}; run `dbento secret set {} --ssh-password`",
            r.from, r.to
        ),
    }
}
