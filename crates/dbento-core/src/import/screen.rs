//! Judges text copied out of another client before it is written or shown: people type a login
//! into the wrong field, and only the keychain may hold one.
//!
//! Nothing here returns or logs a text it refuses. Each rule looks at the text as written and
//! once percent-decoded. A bare password without a telling shape cannot be recognised.

use super::model::{ImportField, SkipReason};
use crate::{Engine, PasteInto, read_pasted_connection};
use dbento_workspace::names_password;
use percent_encoding::percent_decode_str;
use std::borrow::Cow;
use std::net::Ipv6Addr;
use std::path::Path;

/// What a report shows for a driver, parameter or colour that is no plain word.
pub(crate) const UNNAMED: &str = "unnamed";

/// Parameter names that are safe to show even after a password, where an unencoded `&` turns the
/// rest of that password into names of its own.
const PLAIN_NAMES: [&str; 24] = [
    "allowPublicKeyRetrieval",
    "ApplicationName",
    "binaryTransfer",
    "busy_timeout",
    "cache",
    "characterEncoding",
    "connectTimeout",
    "currentSchema",
    "foreign_keys",
    "journal_mode",
    "loggerLevel",
    "loginTimeout",
    "options",
    "prepareThreshold",
    "readOnly",
    "reWriteBatchedInserts",
    "serverTimezone",
    "service",
    "socketTimeout",
    "synchronous",
    "targetServerType",
    "tcpKeepAlive",
    "useUnicode",
    "zeroDateTimeBehavior",
];

/// Whether `refused` holds for `text` as written or once percent-decoded.
fn either(text: &str, refused: impl Fn(&str) -> bool) -> bool {
    refused(text)
        || match percent_decode_str(text).decode_utf8_lossy() {
            Cow::Borrowed(_) => false,
            Cow::Owned(decoded) => refused(&decoded),
        }
}

fn is_login(text: &str) -> bool {
    read_pasted_connection(text, Engine::Postgres, PasteInto::Server).is_some()
}

/// Whether a `?`, `&` or `;` in `text` starts a `name=`, as a URL's options do.
fn has_option(text: &str) -> bool {
    text.split(['?', '&', ';']).skip(1).any(|part| {
        part.split_once('=')
            .is_some_and(|(name, _)| !name.trim().is_empty())
    })
}

/// Whether a query that was cut from a file's path holds an `@`: then the `?` may have stood in a
/// password, and the path holds that password's start.
pub(crate) fn cuts_login(query: &str) -> bool {
    either(query, |q| q.contains('@'))
}

/// As [`cuts_login`] for a server URL, where a parameter's value may hold an `@` of its own.
pub(crate) fn name_cuts_login(query: &str) -> bool {
    let mut names = query.split('&').filter_map(|pair| pair.split('=').next());
    names.any(cuts_login)
}

/// Whether `text` holds a login, a connection string, a named password or a URL's options.
pub(crate) fn holds_secret(text: &str) -> bool {
    either(text, |t| is_login(t) || has_option(t) || names_password(t))
}

fn refuse(field: ImportField, refused: bool) -> Result<(), SkipReason> {
    if refused {
        Err(SkipReason::MayHoldSecret(field))
    } else {
        Ok(())
    }
}

/// Passes `text` for `field` unless it holds a login or options.
pub(crate) fn text(field: ImportField, text: &str) -> Result<(), SkipReason> {
    refuse(field, holds_secret(text))
}

/// Passes a host name, an IPv6 address or a socket path. An allowlist, because `password@host`
/// is no login to the detector. A list of plain hosts is `MultiHost`.
pub(crate) fn host(host: &str) -> Result<(), SkipReason> {
    if host.contains(',') && host.split(',').all(is_list_entry) {
        return Err(SkipReason::MultiHost);
    }
    let ok = if host.starts_with('/') {
        !either(host, |h| h.contains(['@', '?', ';']) || is_login(h))
    } else {
        host.chars().all(in_host_name) || is_ipv6(host)
    };
    refuse(ImportField::Host, !ok)
}

fn in_host_name(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '.' | '_')
}

/// Whether `entry` is one `host` or `host:port` of a host list.
fn is_list_entry(entry: &str) -> bool {
    let entry = entry.trim();
    let (host, port) = entry.rsplit_once(':').unwrap_or((entry, "0"));
    let plain = |h: &str| !h.is_empty() && h.chars().all(in_host_name);
    let numeric = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    is_ipv6(entry) || (numeric && (plain(host) || is_ipv6(host)))
}

/// Whether `host` is an IPv6 address, in brackets or not, with or without a `%zone`.
fn is_ipv6(host: &str) -> bool {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let (address, zone) = match bare.split_once('%') {
        Some((address, zone)) => (address, Some(zone)),
        None => (bare, None),
    };
    // `%be0` is a zone and also an escape, so only an escaped mark of a login refuses it.
    let zone_ok = |zone: &str| {
        let decoded = percent_decode_str(&bare[address.len()..]).decode_utf8_lossy();
        !zone.is_empty()
            && zone.chars().all(in_host_name)
            && !decoded.contains(['@', ':', '/', '?', '&', ';', '='])
    };
    address.parse::<Ipv6Addr>().is_ok() && zone.is_none_or(zone_ok)
}

/// Passes a login's user for `field`; `user@server` is one, `user:password` is not.
pub(crate) fn user(field: ImportField, user: &str) -> Result<(), SkipReason> {
    refuse(field, either(user, |u| u.contains(':') || is_login(u)))
}

/// Passes an SSH host for `field` unless it holds a `:`, escaped or not, and is no IPv6 address.
pub(crate) fn ssh_host(field: ImportField, host: &str) -> Result<(), SkipReason> {
    refuse(field, either(host, |h| h.contains(':')) && !is_ipv6(host))
}

/// Passes a jump host before it is joined to its user, where an `@` would move what stands in
/// front of it into the user.
pub(crate) fn jump_host(host: &str) -> Result<(), SkipReason> {
    refuse(ImportField::SshJump, host.contains('@'))?;
    ssh_host(ImportField::SshJump, host)
}

/// Passes a private key's path; a pasted key is none.
pub(crate) fn identity_file(path: &str) -> Result<(), SkipReason> {
    let pasted = path.contains(char::is_control) || path.contains("-----BEGIN");
    refuse(ImportField::SshIdentityFile, pasted || holds_secret(path))
}

/// Whether a placeholder in `field` that starts at byte `at` may be named in a report: a `$` in
/// a login or in an option's value may belong to the password.
pub(crate) fn may_name_macro(field: &str, at: usize) -> bool {
    !field.contains('@') && !field.as_bytes()[..at].iter().any(|b| b"?&;".contains(b))
}

/// Whether the name of the file or folder `path` may be shown and copied. The rest of the path is
/// where the user keeps the project, and is not judged.
pub(crate) fn file_name_ok(path: &Path) -> bool {
    path.file_name()
        .is_none_or(|name| !holds_secret(&name.to_string_lossy()))
}

fn is_word(text: &str, also: &[char]) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-') || also.contains(&c))
}

/// `text` when it is a plain word, such as a driver's or a parameter's name, else [`UNNAMED`].
pub(crate) fn word(text: &str) -> &str {
    if is_word(text, &[]) { text } else { UNNAMED }
}

/// As [`word`] for a colour, which may be `#ff0000` or `255,0,0`.
pub(crate) fn color_word(text: &str) -> &str {
    if is_word(text, &['#', ',']) {
        text
    } else {
        UNNAMED
    }
}

/// Splits a URL's query into names and raw values. A name that may be a piece of a password
/// becomes [`UNNAMED`]; one of `used`, in any case, is always kept.
pub(crate) fn query_pairs<'a>(query: &'a str, used: &[&str]) -> Vec<(&'a str, &'a str)> {
    let known = |list: &[&str], name: &str| list.iter().any(|n| n.eq_ignore_ascii_case(name));
    let mut after_password = false;
    let mut pairs = Vec::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let written = pair.contains('=');
        let shown = known(used, name)
            || (written && word(name) == name && (!after_password || known(&PLAIN_NAMES, name)));
        pairs.push((if shown { name } else { UNNAMED }, value));
        after_password |= names_secret(name);
    }
    pairs
}

fn names_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let signs = ["pass", "pwd", "secret", "token"];
    // `sslkey` holds one, `allowPublicKeyRetrieval` does not.
    name.ends_with("key") || signs.iter().any(|sign| name.contains(sign))
}

/// A source connection's name as it may be shown, and the text its Dbento name is made from.
#[derive(Debug)]
pub(crate) struct Label<'a> {
    /// The name, or a stand-in.
    pub(crate) shown: String,
    /// Empty for a stand-in, which gives the fallback name.
    pub(crate) base: &'a str,
    /// Whether the source's name was refused.
    pub(crate) withheld: bool,
}

/// The label of the connection called `name` that stands at `index`, from 0, in its source's file.
/// A stand-in carries that place, counted from 1, so the user can find the connection there.
pub(crate) fn label(name: &str, index: usize) -> Label<'_> {
    let withheld = holds_secret(name);
    if withheld {
        Label {
            shown: format!("(name withheld #{})", index + 1),
            base: "",
            withheld,
        }
    } else {
        Label {
            shown: name.to_owned(),
            base: name,
            withheld,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The table the workspace's own rule is tested against, so the two can't drift apart.
    const CASES: &str = include_str!("../../../dbento-workspace/tests/login_cases.tsv");

    #[test]
    fn the_import_refuses_every_flagged_case() {
        let mut wrong = Vec::new();
        for line in CASES.lines().skip(1) {
            let columns: Vec<&str> = line.split('\t').collect();
            let [kind, value, verdict, import, _] = columns[..] else {
                panic!("five columns: {line}");
            };
            let judged = match kind {
                "host" => host(value),
                "ssh_host" => ssh_host(ImportField::SshHost, value),
                "user" => user(ImportField::User, value),
                "name" => text(ImportField::Database, value),
                "path" => text(ImportField::Path, value).and(identity_file(value)),
                // No importer reads these two.
                "uri" | "key" => {
                    assert_eq!(import, "-", "{line}");
                    continue;
                }
                _ => panic!("unknown kind in {line}"),
            };
            assert!(verdict != "login" || import == "refused", "{line}");
            if judged.is_err() != (import == "refused") {
                wrong.push(line);
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}
