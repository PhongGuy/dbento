//! Carries a renamed connection's saved keychain secrets to its new name.
//!
//! The pure pieces: which keychain entries a rename pairs, which of them hold a secret,
//! and the move itself. The shell sequences them after an outside reload.

use std::path::Path;

use std::borrow::Cow;

use dbento_core::{
    ConnectionConfig, RenameMatch, SecretError, SecretKey, SecretRename, SecretStore, SshHome,
    Workspace, adopt_secret, ai_password_env_var, ai_password_move, bind_key_from_disk,
    key_passphrase_env_var, login_shown, proxy_password_env_var, proxy_password_move, resolve_ssh,
    secret_env_var, ssh_key_passphrase_env_var, ssh_password_env_var,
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

/// Reads both names of every carried slot; an unavailable keychain reads as empty, as
/// secret resolution treats it, and any other failure is returned.
pub fn probe(store: &dyn SecretStore, keys: &RenameKeys) -> Result<Held, SecretError> {
    let has = |key: &SecretKey| match store.get(key) {
        Ok(found) => Ok(found.is_some()),
        Err(SecretError::Unavailable { .. }) => Ok(false),
        Err(e) => Err(e),
    };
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

/// The question for a SameLogin rename: Keep (0, default and cancel) or Move (1).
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
    let detail = format!(
        "{from} was renamed to {to} in dbento.toml, and these settings changed too: {keys}. \
         Saved {what} for: {from_target}. Now: {to_target}. Move it only if this is the same login.",
        from = r.from,
        to = r.to,
        keys = r.changed.join(", "),
        from_target = r.from_target,
        to_target = r.to_target,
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
