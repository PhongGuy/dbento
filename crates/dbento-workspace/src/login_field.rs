//! Recognises a login typed into a plain field of `dbento.toml`, and masks it wherever the field
//! is shown. Nothing here keeps, returns or logs a text it withholds.

use crate::{ConnectionConfig, Engine, ProxyConfig};
use percent_encoding::percent_decode_str;
use std::borrow::Cow;
use std::net::Ipv6Addr;
use toml::{Table, Value};

/// What stands in place of a withheld text.
pub const WITHHELD: &str = "(withheld)";

/// The version of what [`withheld_text`] withholds. Raise it whenever a key joins [`JUDGED`] or
/// `holds_login` learns something new, so lists stored before that are cleaned again.
#[doc(hidden)]
pub const MASK_VERSION: u32 = 1;

/// A field that may hold a login: its key, never its value.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginField {
    key: &'static str,
    sure: bool,
    encoded: bool,
}

impl LoginField {
    /// The field's key in `dbento.toml`, such as `host` or `ssh.user`.
    pub fn key(self) -> &'static str {
        self.key
    }

    /// Whether the text can hardly be anything but a login. A user may hold a `:`, and a folder's
    /// name anything at all, so neither is sure.
    pub fn is_sure(self) -> bool {
        self.sure
    }

    /// Whether the `:` that flags a user stands in the file only as `%3A`.
    pub fn is_encoded(self) -> bool {
        self.encoded
    }
}

/// How a field is judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// A database or proxy host.
    Host,
    /// `ssh.host`, where `user@host` is no login.
    SshHost,
    /// Any user name.
    User,
    /// A database, namespace, setting, profile, region or folder.
    Name,
    /// A database file or a key file.
    Path,
    /// MongoDB's `uri`, of which only the user is withheld.
    Uri,
    /// An AWS access key id.
    Key,
    /// A text refused where it stands, such as an unknown engine or a wrong key: a login pasted
    /// there may be any part of one, so each mark of a login counts on its own.
    Refused,
}

/// `text` as it may be shown: itself, or [`WITHHELD`] where it may hold a login. A `uri` keeps
/// everything but its user.
pub fn shown(kind: FieldKind, text: &str) -> Cow<'_, str> {
    if kind == FieldKind::Uri {
        return match uri_login(text) {
            Some(login) => Cow::Owned(format!(
                "{}{WITHHELD}{}",
                &text[..login.start],
                &text[login.end..]
            )),
            None => Cow::Borrowed(text),
        };
    }
    if holds_login(kind, text) {
        Cow::Borrowed(WITHHELD)
    } else {
        Cow::Borrowed(text)
    }
}

/// A refused `text` as an error may quote it.
pub(crate) fn refused_text(text: &str) -> Cow<'_, str> {
    shown(FieldKind::Refused, text)
}

/// The refused entry `at` of the list `key`, by its text or, where that is withheld, its place.
pub(crate) fn refused_entry(key: &str, at: usize, text: &str) -> String {
    match refused_text(text) {
        text if text == WITHHELD => format!("`{key}` entry {}", at + 1),
        text => format!("`{key}` entry `{text}`"),
    }
}

/// An SSH login, `user@host:port`, as it may be shown: its user and its host are each judged, and
/// only a flagged one is withheld. A proxy's login is [`ProxyConfig::shown_login`].
pub fn shown_login(login: &str) -> String {
    let (user, address) = match login.rsplit_once('@') {
        Some((user, address)) => (Some(user), address),
        None => (None, login),
    };
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, &address[host.len()..])
        }
        _ => (address, ""),
    };
    let user = user.map_or_else(String::new, |u| format!("{}@", shown(FieldKind::User, u)));
    format!("{user}{}{port}", shown(FieldKind::SshHost, host))
}

impl ProxyConfig {
    /// [`ProxyConfig::login`] as it may be shown. Built from the fields, since a proxy user may
    /// hold an `@` that no text of the whole login could tell from its host's.
    #[doc(hidden)]
    pub fn shown_login(&self) -> Option<String> {
        let user = self.user.as_deref()?;
        crate::workspace::proxy_login(
            self.kind,
            &shown(FieldKind::Host, &self.host),
            self.port,
            Some(&shown(FieldKind::User, user)),
        )
    }
}

/// The texts of one key; several settings or jump hosts are one key.
type Texts = fn(&ConnectionConfig) -> Vec<&str>;

/// Every field that is judged: hosts first, then users, names, paths and the key id.
const JUDGED: [(FieldKind, &str, Texts); 18] = [
    (FieldKind::Host, "host", |c| c.host().into_iter().collect()),
    (FieldKind::Host, "proxy.host", |c| {
        c.proxy().map(|p| p.host.as_str()).into_iter().collect()
    }),
    (FieldKind::SshHost, "ssh.host", |c| {
        c.ssh().map(|s| s.host()).into_iter().collect()
    }),
    (FieldKind::User, "user", |c| {
        c.user().filter(|_| !from_uri(c)).into_iter().collect()
    }),
    (FieldKind::User, "read_only_user", |c| {
        c.read_only_user().into_iter().collect()
    }),
    (FieldKind::User, "ai.user", |c| {
        c.ai().and_then(|ai| ai.user()).into_iter().collect()
    }),
    (FieldKind::User, "ssh.user", |c| {
        c.ssh().and_then(|s| s.user()).into_iter().collect()
    }),
    (FieldKind::User, "ssh.jump", |c| {
        let hops = c.ssh().and_then(|s| s.jump()).into_iter().flatten();
        hops.filter_map(|hop| hop.user()).collect()
    }),
    (FieldKind::Uri, "uri", |c| c.uri().into_iter().collect()),
    (FieldKind::Name, "database", |c| {
        c.database().filter(|_| !from_uri(c)).into_iter().collect()
    }),
    (FieldKind::Name, "namespace", |c| {
        c.namespace().into_iter().collect()
    }),
    (FieldKind::Name, "settings", |c| {
        c.settings().values().map(String::as_str).collect()
    }),
    (FieldKind::Name, "profile", |c| {
        c.profile().into_iter().collect()
    }),
    (FieldKind::Name, "region", |c| {
        c.region().into_iter().collect()
    }),
    (FieldKind::Name, "folder", |c| {
        c.folder().map(|f| f.as_str()).into_iter().collect()
    }),
    (FieldKind::Path, "path", |c| {
        c.written_path().into_iter().collect()
    }),
    (FieldKind::Path, "ssh.identity_file", |c| {
        c.ssh()
            .and_then(|s| s.identity_file())
            .into_iter()
            .collect()
    }),
    (FieldKind::Key, "access_key_id", |c| {
        c.access_key_id().into_iter().collect()
    }),
];

/// Whether the user and database are read out of `uri`, so that only that key is told.
fn from_uri(conn: &ConnectionConfig) -> bool {
    conn.engine() == Engine::Mongodb
}

/// The keys [`ConnectionConfig::login_fields`] judges, for a test that covers each of them.
#[doc(hidden)]
pub fn login_field_keys() -> impl Iterator<Item = &'static str> {
    JUDGED.iter().map(|(_, key, _)| *key)
}

impl ConnectionConfig {
    /// The fields that may hold a login: hosts first, then users, names, paths and the key id.
    /// Computed from the loaded text each time; no value is kept.
    pub fn login_fields(&self) -> Vec<LoginField> {
        JUDGED
            .iter()
            .filter(|(kind, _, texts)| texts(self).into_iter().any(|t| holds_login(*kind, t)))
            .map(|(kind, key, texts)| LoginField {
                key,
                sure: *key != "folder" && !matches!(kind, FieldKind::User | FieldKind::Uri),
                // The parser refuses a plain `:` in a URI's user.
                encoded: *kind == FieldKind::Uri
                    || *kind == FieldKind::User
                        && !texts(self).into_iter().any(|t| t.contains(':')),
            })
            .collect()
    }
}

/// A `dbento.toml` text with every value that may hold a login withheld, and without comments,
/// folders and colours. A judged key of the wrong type is left out. None when it is not TOML.
#[doc(hidden)]
pub fn withheld_text(text: &str) -> Option<String> {
    let mut root: Table = toml::from_str(text).ok()?;
    root.remove("folders");
    match root.get_mut("connections") {
        Some(Value::Table(connections)) => {
            for (_, connection) in connections.iter_mut() {
                if let Value::Table(table) = connection {
                    withhold(table);
                } else {
                    // Its name still counts, whatever stands in its place.
                    *connection = Value::Table(Table::new());
                }
            }
        }
        Some(_) => {
            root.remove("connections");
        }
        None => {}
    }
    toml::to_string(&root).ok()
}

/// Withholds what each judged key of one connection's table holds.
fn withhold(connection: &mut Table) {
    connection.remove("color");
    connection.remove("folder");
    for (kind, key, _) in JUDGED {
        let Some((outer, inner)) = key.split_once('.') else {
            withhold_key(connection, kind, key);
            continue;
        };
        match connection.get_mut(outer) {
            Some(Value::Table(table)) => withhold_key(table, kind, inner),
            Some(_) => {
                connection.remove(outer);
            }
            None => {}
        }
    }
}

/// Withholds what `key` of `table` holds: a text, the texts of `settings` or the hops of `jump`.
fn withhold_key(table: &mut Table, kind: FieldKind, key: &str) {
    let readable = match (key, table.get_mut(key)) {
        (_, None) => true,
        ("settings", Some(Value::Table(settings))) => {
            settings.retain(|_, value| value.is_str());
            for (_, value) in settings.iter_mut() {
                withhold_with(value, |text| shown(kind, text).into_owned());
            }
            true
        }
        ("jump", Some(Value::Array(hops))) => {
            hops.retain(Value::is_str);
            for hop in hops {
                withhold_with(hop, shown_hop);
            }
            true
        }
        ("settings" | "jump", Some(_)) => false,
        (_, Some(value)) => withhold_with(value, |text| shown(kind, text).into_owned()),
    };
    if !readable {
        table.remove(key);
    }
}

/// Puts `mask` of its text in `value`'s place; false when it is not a text.
fn withhold_with(value: &mut Value, mask: impl Fn(&str) -> String) -> bool {
    let Value::String(text) = value else {
        return false;
    };
    *text = mask(text);
    true
}

/// A `jump` entry as written, with only a flagged user withheld, so it still names its host.
fn shown_hop(entry: &str) -> String {
    let (scheme, rest) = match entry.strip_prefix("ssh://") {
        Some(rest) => ("ssh://", rest),
        None => ("", entry),
    };
    match rest.rsplit_once('@') {
        Some((user, address)) => {
            format!("{scheme}{}@{address}", shown(FieldKind::User, user))
        }
        None => entry.to_owned(),
    }
}

impl ConnectionConfig {
    /// The keys of a masked list's connection that hold [`WITHHELD`], as `login_fields` names them.
    #[doc(hidden)]
    pub fn withheld_fields(&self) -> impl Iterator<Item = &'static str> {
        JUDGED
            .iter()
            .filter(|(_, _, texts)| texts(self).into_iter().any(|t| t.contains(WITHHELD)))
            .map(|(_, key, _)| *key)
    }
}

/// The one predicate behind the masks and [`ConnectionConfig::login_fields`]. A change that flags
/// more raises [`MASK_VERSION`].
fn holds_login(kind: FieldKind, text: &str) -> bool {
    match kind {
        FieldKind::Host => {
            !rooted(text)
                && !is_ipv6(text)
                && either(text, |t| t.contains('@') || names_password(t))
        }
        FieldKind::SshHost => {
            // The scheme's own `:` is no password's.
            !is_ipv6(text)
                && either(text, |t| {
                    has_credentials(t.strip_prefix("ssh://").unwrap_or(t))
                })
        }
        FieldKind::User => either(text, |t| t.contains(':')),
        FieldKind::Name => {
            !rooted(text)
                && !on_drive(text)
                && either(text, |t| has_credentials(t) || names_password(t))
        }
        FieldKind::Path => either(text, |t| {
            url_rest(t).is_some_and(|rest| has_credentials(rest) || names_password(rest))
        }),
        FieldKind::Uri => uri_login(text).is_some(),
        FieldKind::Key => either(text, |t| {
            let id = t.to_ascii_uppercase();
            id.contains(':') && (id.starts_with("AKIA") || id.starts_with("ASIA"))
        }),
        FieldKind::Refused => either(text, |t| t.contains([':', '@']) || names_password(t)),
    }
}

fn decoded(text: &str) -> Cow<'_, str> {
    percent_decode_str(text).decode_utf8_lossy()
}

/// Whether `test` holds for `text` as written or once percent-decoded.
fn either(text: &str, test: impl Fn(&str) -> bool) -> bool {
    test(text) || test(&decoded(text))
}

/// A `:` before the last `@`, as in `user:password@host`.
fn has_credentials(text: &str) -> bool {
    text.rsplit_once('@')
        .is_some_and(|(login, _)| login.contains(':'))
}

/// Whether `text` sets a password by name, as in `pwd = x`. A `pass` counts only as a word of its
/// own, since `compass=1` sets none.
#[doc(hidden)]
pub fn names_password(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.match_indices('=').any(|(at, _)| {
        let name = text[..at].trim_end();
        let own_word = |before: &str| !before.ends_with(char::is_alphanumeric);
        ["password", "passwd", "pwd"]
            .iter()
            .any(|word| name.ends_with(word))
            || name.strip_suffix("pass").is_some_and(own_word)
    })
}

/// A path with one leading `/`, such as a socket's. Two start a URL without its scheme.
fn rooted(text: &str) -> bool {
    text.starts_with('/') && !text.starts_with("//")
}

/// A Windows path such as `C:\data`.
fn on_drive(text: &str) -> bool {
    matches!(text.as_bytes(), [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic())
}

/// What follows a URL's `//`. A path is also shown joined to its folder, so the URL may start
/// anywhere in it.
fn url_rest(text: &str) -> Option<&str> {
    text.strip_prefix("//")
        .or_else(|| text.split_once("://").map(|(_, rest)| rest))
}

/// An IPv6 address as written, in brackets or not, with or without a `%zone`.
fn is_ipv6(host: &str) -> bool {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let (address, zone) = bare.split_once('%').unwrap_or((bare, ""));
    let in_zone = |c: char| c.is_alphanumeric() || matches!(c, '-' | '.' | '_');
    address.parse::<Ipv6Addr>().is_ok() && zone.chars().all(in_zone)
}

/// Where a MongoDB `uri` holds a user with a `:`, which the parser lets through only encoded.
fn uri_login(uri: &str) -> Option<std::ops::Range<usize>> {
    let start = uri.find("://")? + 3;
    let rest = &uri[start..];
    if let Some((user, _)) = rest.rsplit_once('@') {
        return either(user, |u| u.contains(':')).then_some(start..start + user.len());
    }
    // With its `@` encoded too, the login stands where the hosts do.
    let hosts = &rest[..rest.find(['/', '?']).unwrap_or(rest.len())];
    has_credentials(&decoded(hosts)).then_some(start..start + hosts.len())
}
