//! The connection form's proxy section as values: what its controls show for a loaded
//! `proxy` table, and the table Save writes back. Untouched keys keep their spelling.

use dbento_core::{ProxyKind, ProxySpec};

use crate::connection_dialog::parse_port;

/// The note under the proxy section while it is on.
pub const PROXY_NOTE: &str = "The database host is resolved by the proxy, not on this machine.";
/// The proxy note while the SSH rows are open: the proxy now resolves the SSH server.
pub const PROXY_SSH_NOTE: &str =
    "The SSH server's host is resolved by the proxy; the database host by the SSH server.";
/// The line shown when a saved proxy login changed and no password is typed for the new one.
pub const PROXY_PASSWORD_AGAIN: &str = "Enter the proxy password again";
/// The refusal for a typed proxy password without a proxy user to store it under.
pub const PROXY_USER_NEEDED: &str = "Enter the proxy user to store a password";

/// What the proxy controls hold, text untrimmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyTyped {
    /// The "Connect through a proxy" tick.
    pub on: bool,
    /// The kind segment.
    pub kind: ProxyKind,
    /// The proxy host.
    pub host: String,
    /// The proxy port; it has no default.
    pub port: String,
    /// The proxy user; empty means none.
    pub user: String,
}

/// Which proxy control a refusal is about; the form maps it to its `Field`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyField {
    /// The proxy host.
    Host,
    /// The proxy port.
    Port,
}

/// Unticked SOCKS5 with empty rows for None; every key for a loaded table.
pub fn proxy_shown(loaded: Option<&ProxySpec>) -> ProxyTyped {
    let Some(spec) = loaded else {
        return ProxyTyped {
            on: false,
            kind: ProxyKind::Socks5,
            host: String::new(),
            port: String::new(),
            user: String::new(),
        };
    };
    ProxyTyped {
        on: true,
        kind: spec.kind,
        host: spec.host.clone(),
        port: spec.port.to_string(),
        user: spec.user.clone().unwrap_or_default(),
    }
}

/// None when unticked; a control equal to what it showed keeps the loaded value.
pub fn proxy_spec(
    loaded: Option<&ProxySpec>,
    typed: &ProxyTyped,
) -> Result<Option<ProxySpec>, (ProxyField, String)> {
    if !typed.on {
        return Ok(None);
    }
    // Each key compares the control against what it showed for the loaded table; only a
    // changed control is re-read. Matching on `loaded` too keeps a new table's empty rows refused.
    let shown = proxy_shown(loaded);
    let text = |s: &str| Some(s.trim().to_owned()).filter(|t| !t.is_empty());

    let host = match (loaded, typed.host == shown.host) {
        (Some(spec), true) => spec.host.clone(),
        _ => text(&typed.host).ok_or((ProxyField::Host, "Enter the proxy host".to_owned()))?,
    };
    let port = match (loaded, typed.port == shown.port) {
        (Some(spec), true) => spec.port,
        _ => {
            let p =
                text(&typed.port).ok_or((ProxyField::Port, "Enter the proxy port".to_owned()))?;
            parse_port(&p).map_err(|says| (ProxyField::Port, says))?
        }
    };
    let user = match (loaded, typed.user == shown.user) {
        (Some(spec), true) => spec.user.clone(),
        _ => text(&typed.user),
    };

    let mut spec = ProxySpec::new(typed.kind, host, port);
    spec.user = user;
    Ok(Some(spec))
}

/// Whether a saved login changed to another login with no password typed.
pub fn password_again(loaded: Option<&ProxySpec>, now: Option<&ProxySpec>, typed: bool) -> bool {
    let was = loaded.and_then(ProxySpec::login);
    let is = now.and_then(ProxySpec::login);
    !typed && was.is_some() && is.is_some() && was != is
}
