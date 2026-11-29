//! The `url` of a libsql connection: the forms a file may hold, and the canonical origin a saved
//! token is pinned to. No message quotes the value, which may hold a token.
#![cfg_attr(not(test), allow(dead_code))]

use url::{Host, Url};

const NOT_A_URL: &str = "`url` must be a libsql://, https:// or http:// URL with a host";
const USERINFO: &str = "`url` must not hold a user or password: the auth token goes in the \
     keychain or a DBENTO_SECRET_* variable";
const AUTH_TOKEN: &str = "`url` must not hold authToken: keep the token in the keychain or a \
     DBENTO_SECRET_* variable, never in dbento.toml";
const TLS: &str =
    "`url` must not hold tls: for a local server without TLS write http://127.0.0.1:<port>";
const QUERY: &str = "`url` must not hold a query string";
const FRAGMENT: &str = "`url` must not hold a fragment";
const PLAIN_HTTP: &str = "`url` uses http on a host that is not this machine: use libsql:// or \
     https://, since the token would travel in clear";

/// Why a `url` was refused; neither case holds the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UrlFault {
    /// A user, a password or an `authToken` parameter: reported with code `secret`.
    Secret(&'static str),
    /// Any other fault: the scheme, a missing host, a query, a fragment or remote plain http.
    Invalid(&'static str),
}

/// Ok when `text` may be written as a libsql `url`.
pub(crate) fn check(text: &str) -> Result<(), UrlFault> {
    parse(text).map(|_| ())
}

/// `scheme://host:port[/path]`: `libsql` written `https`, host lowercased, default port filled,
/// trailing slashes dropped. None when `check` refuses `text`.
pub(crate) fn canonical(text: &str) -> Option<String> {
    let url = parse(text).ok()?;
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    let path = url.path().trim_end_matches('/');
    Some(format!("{}://{host}:{port}{path}", url.scheme()))
}

/// `host[:port][/path]` with the port only when not the scheme's default; None when refused.
pub(crate) fn display(text: &str) -> Option<String> {
    let url = parse(text).ok()?;
    let host = url.host_str()?;
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = url.path().trim_end_matches('/');
    Some(format!("{host}{port}{path}"))
}

/// Parses and judges `text` in a fixed order: scheme and host, userinfo, query, fragment, then
/// plain http off this machine. `libsql://` is read as `https://`, since `url` treats `libsql`
/// as an opaque scheme with no host normalisation or default port.
fn parse(text: &str) -> Result<Url, UrlFault> {
    let rewritten = if let Some(prefix) = text.get(..9)
        && prefix.eq_ignore_ascii_case("libsql://")
        && let Some(rest) = text.get(9..)
    {
        format!("https://{rest}")
    } else {
        text.to_owned()
    };
    let url = Url::parse(&rewritten).map_err(|_| UrlFault::Invalid(NOT_A_URL))?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str().is_none_or(str::is_empty) {
        return Err(UrlFault::Invalid(NOT_A_URL));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UrlFault::Secret(USERINFO));
    }
    if url.query().is_some() {
        // A token anywhere outranks the other keys, so its stronger advice is the one shown.
        let keys: Vec<_> = url.query_pairs().map(|(k, _)| k).collect();
        if keys.iter().any(|k| k.eq_ignore_ascii_case("authToken")) {
            return Err(UrlFault::Secret(AUTH_TOKEN));
        }
        if keys.iter().any(|k| k.eq_ignore_ascii_case("tls")) {
            return Err(UrlFault::Invalid(TLS));
        }
        return Err(UrlFault::Invalid(QUERY));
    }
    if url.fragment().is_some() {
        return Err(UrlFault::Invalid(FRAGMENT));
    }
    // Plain http is fine only when the token never leaves this machine.
    let loopback = match url.host() {
        Some(Host::Domain(d)) => d == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if url.scheme() == "http" && !loopback {
        return Err(UrlFault::Invalid(PLAIN_HTTP));
    }
    Ok(url)
}

#[cfg(test)]
mod tests;
