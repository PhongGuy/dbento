//! One entry of the ssh table's `jump` list, in OpenSSH's `ProxyJump` grammar.

use std::fmt;

/// A jump host the tunnel passes through: `[user@]host[:port]`, read fail-closed.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JumpSpec {
    user: Option<String>,
    host: String,
    port: Option<u16>,
}

impl JumpSpec {
    /// Reads one comma-free entry: `[user@]host[:port]`, `ssh://[user@]host[:port]` or
    /// `[user@][v6]:port`. The error says why the entry is refused.
    pub fn parse(entry: &str) -> Result<JumpSpec, String> {
        // Entries are comma-separated wherever ProxyJump is written, so a comma never belongs to one.
        if entry.contains(',') {
            return Err("must not hold `,`".to_owned());
        }
        // The URI form may not percent-encode, so nothing escapes the checks below.
        let rest = match entry.strip_prefix("ssh://") {
            Some(rest) if rest.contains('%') => return Err("must not hold `%`".to_owned()),
            Some(rest) => rest,
            None => entry,
        };
        // A user may itself hold `@`, so only the last one separates it from the host.
        let (user, hostport) = match rest.rsplit_once('@') {
            Some((user, hostport)) => (Some(valid_user(user)?), hostport),
            None => (None, rest),
        };
        let (host, port) = if let Some(inner) = hostport.strip_prefix('[') {
            let (host, after) = inner
                .split_once(']')
                .ok_or_else(|| "has `[` without `]`".to_owned())?;
            let ipv6 = |c: char| c.is_ascii_hexdigit() || matches!(c, ':' | '.');
            if host.is_empty() || !host.chars().all(ipv6) {
                return Err("must hold an IPv6 address inside `[]`".to_owned());
            }
            let port = match after {
                "" => None,
                _ => Some(
                    after
                        .strip_prefix(':')
                        .ok_or_else(|| "may only have `:port` after `]`".to_owned())?,
                ),
            };
            (host, port)
        } else {
            let (host, port) = match hostport.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (hostport, None),
            };
            if port.is_some_and(|p| p.contains(':')) {
                return Err("has more than one `:`; write an IPv6 host in `[]`".to_owned());
            }
            // OpenSSH's host alias charset, minus the `:` that would read as a port.
            let named = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
            if host.is_empty() || host.starts_with('-') || !host.chars().all(named) {
                return Err(
                    "needs a host of letters, digits, `.`, `-` and `_`, not starting with `-`"
                        .to_owned(),
                );
            }
            (host, port)
        };
        let port = port.map(valid_port).transpose()?;
        Ok(JumpSpec {
            user: user.map(str::to_owned),
            host: host.to_owned(),
            port,
        })
    }

    /// The user to sign in as, if written.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    /// The host or `~/.ssh/config` alias; an IPv6 address without its brackets.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The port, if written.
    pub fn port(&self) -> Option<u16> {
        self.port
    }
}

fn valid_user(user: &str) -> Result<&str, String> {
    if user.is_empty() {
        return Err("has an empty user before `@`".to_owned());
    }
    if user.starts_with('-') || user.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("needs a user without spaces, not starting with `-`".to_owned());
    }
    Ok(user)
}

// Decimal digits only, so `+22` and the like never pass as a port.
fn valid_port(port: &str) -> Result<u16, String> {
    port.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| port.parse::<u16>().ok())
        .flatten()
        .filter(|p| *p != 0)
        .ok_or_else(|| "needs a port between 1 and 65535".to_owned())
}

impl fmt::Display for JumpSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(user) = &self.user {
            write!(f, "{user}@")?;
        }
        if self.host.contains(':') {
            write!(f, "[{}]", self.host)?;
        } else {
            f.write_str(&self.host)?;
        }
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        Ok(())
    }
}
