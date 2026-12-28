//! Where a pasted URL's user, password, hosts, path and options begin and end.
//!
//! No reading may put part of a password into a visible part: an ambiguous text is refused.

use super::ConnectionUrlError::{self, Unencoded};
use std::ops::Range;

pub(super) struct Opt<'a> {
    pub(super) name: &'a str,
    pub(super) value: &'a str, // as written, braces included
    at: Range<usize>,
}
pub(super) struct Parts<'a> {
    pub(super) user: Option<&'a str>,
    pub(super) password: Option<&'a str>,
    pub(super) hosts: &'a str,
    pub(super) path: &'a str, // with its leading `/`, or empty
    pub(super) options: Vec<Opt<'a>>,
    pub(super) semicolons: bool, // the options are `;k=v`, whose values are not percent-encoded
    pub(super) fragment: bool,
}

/// Splits what follows `scheme://`. `mssql` also ends the authority at `;`.
pub(super) fn split<'a>(
    rest: &'a str,
    mssql: bool,
    known: impl Fn(&str) -> bool,
) -> Result<Parts<'a>, ConnectionUrlError> {
    let ends = |c: char| matches!(c, '/' | '?' | '#') || (mssql && c == ';');
    let end = rest.find(ends).unwrap_or(rest.len());
    let strict = &rest[..end];
    let (options, ..) = options(rest, end, mssql);
    // Steps 1 and 2: every later `@` sits in a known option's value, so the strict reading holds.
    let in_known = |i: usize| options.iter().any(|o| known(o.name) && o.at.contains(&i));
    if rest[end..]
        .match_indices('@')
        .all(|(i, _)| in_known(end + i))
    {
        return parts(rest, strict.rfind('@'), end, mssql);
    }
    // Step 3: one `@` in all, after what can only be `user:password`. Step 4: refuse the rest.
    let mut ats = rest.match_indices('@');
    let (Some((at, _)), None) = (ats.next(), ats.next()) else {
        return Err(Unencoded);
    };
    if !strict.contains(':') || is_host_port(strict) || names_option(&rest[..at]) {
        return Err(Unencoded);
    }
    let from = at + 1;
    let end = rest[from..].find(ends).map_or(rest.len(), |i| from + i);
    parts(rest, Some(at), end, mssql)
}

fn parts(
    rest: &str,
    at: Option<usize>,
    end: usize,
    mssql: bool,
) -> Result<Parts<'_>, ConnectionUrlError> {
    let userinfo = at.map(|at| &rest[..at]);
    let (user, password) = match userinfo.map(|u| u.split_once(':').ok_or(u)) {
        None => (None, None),
        Some(Ok((user, password))) => (Some(user), Some(password)),
        Some(Err(user)) => (Some(user), None),
    };
    let (options, path_end, semicolons) = options(rest, end, mssql);
    let path = &rest[end..path_end];
    // `/shop&password=x`, a mistyped `?`, would show the password as the database.
    if names_option(path) {
        return Err(Unencoded);
    }
    let hosts = &rest[at.map_or(0, |at| at + 1)..end];
    let fragment = !semicolons && rest[end..].contains('#');
    Ok(Parts {
        user,
        password,
        hosts,
        path,
        options,
        semicolons,
        fragment,
    })
}

/// The options from `from` on, where the path before them ends, and whether they are `;k=v`.
fn options(rest: &str, from: usize, mssql: bool) -> (Vec<Opt<'_>>, usize, bool) {
    let opens = |c: char| matches!(c, '?' | '#') || (mssql && c == ';');
    let start = rest[from..].find(opens).map_or(rest.len(), |i| from + i);
    let semicolons = rest[start..].starts_with(';');
    let mut list = Vec::new();
    if start == rest.len() || rest[start..].starts_with('#') {
        return (list, start, false);
    }
    // `;k=v` has no fragment, so a `#` there belongs to the value.
    let hash = rest[start..].find('#').filter(|_| !semicolons);
    let stop = hash.map_or(rest.len(), |i| start + i);
    let mut pos = start + 1;
    while pos < stop {
        let text = &rest[pos..stop];
        let plain = text
            .find(if semicolons { ';' } else { '&' })
            .unwrap_or(text.len());
        let name_end = text.find('=').filter(|e| *e < plain);
        let braced = name_end
            .filter(|_| semicolons)
            .and_then(|e| Some(e + 1 + brace(&text[e + 1..])?));
        let len = braced.unwrap_or(plain);
        let value = name_end.map_or(len, |e| e + 1);
        list.push(Opt {
            name: &text[..name_end.unwrap_or(len)],
            value: &text[value..len],
            at: pos + value..pos + len,
        });
        pos += len + 1;
    }
    (list, start, semicolons)
}

/// The length of a `{...}` value (`}}` is one brace) that ends at `;` or the end; else None.
fn brace(text: &str) -> Option<usize> {
    let mut chars = text.strip_prefix('{')?.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '}' && chars.next_if(|(_, n)| *n == '}').is_none() {
            let len = i + 2;
            return (len == text.len() || text[len..].starts_with(';')).then_some(len);
        }
    }
    None
}

/// Whether `text` is one whole `host[:port]`.
pub(super) fn is_host_port(text: &str) -> bool {
    let (host_ok, port) = match text.strip_prefix('[').and_then(|t| t.split_once(']')) {
        Some((v6, port)) => (v6.parse::<std::net::Ipv6Addr>().is_ok(), port),
        None => {
            let (host, port) = text.split_at(text.find(':').unwrap_or(text.len()));
            let ok = |c: char| c.is_alphanumeric() || matches!(c, '-' | '.' | '_');
            (!host.is_empty() && host.chars().all(ok), port)
        }
    };
    let digits = |p: &str| (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
    host_ok && (port.is_empty() || port.strip_prefix(':').is_some_and(digits))
}

/// Whether `text` holds `name=` right after a `?`, `&` or `;`.
pub(super) fn names_option(text: &str) -> bool {
    text.split(['?', '&', ';']).skip(1).any(|part| {
        let name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
        part.split_once('=')
            .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(name))
    })
}
