//! What a connect error may still say when a field of its connection may hold a login. A server,
//! a driver or a command can quote that field back in any form, so none of their words are shown.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use super::{ConnectCause, ConnectError};
use crate::{ConnectionConfig, Engine};
use dbento_workspace::{FieldKind, WITHHELD, shown, shown_login};

/// Why a message is missing, naming the flagged `field`: a sentence of its own.
pub(crate) fn because(field: &str) -> String {
    format!("The {}", why_withheld(field))
}

/// [`because`] without its article, to follow a part of a sentence.
fn why_withheld(field: &str) -> String {
    match field {
        // A `:` in a user is legal, so these only may hold a password, and may be right as they are.
        "user" | "read_only_user" | "ai.user" | "ssh.user" | "ssh.jump" | "uri" => {
            format!("error message is withheld, because `{field}` may hold a password.")
        }
        _ => format!(
            "error message is withheld, because `{field}` looks like it holds a login. Correct that field to see it."
        ),
    }
}

/// What an error says when its cause is not known.
const COULD_NOT_CONNECT: &str = "could not connect.";

/// What a failure to read the SSH settings says, whichever error carries it.
pub(crate) const SSH_SETTINGS: &str = "the SSH settings could not be read.";

/// The first field of `conn` that may hold a login and that a server, a driver or `ssh` may
/// repeat. None of them sees the folder.
pub(crate) fn first_flagged(conn: &ConnectionConfig) -> Option<&'static str> {
    let mut keys = conn.login_fields().into_iter().map(|field| field.key());
    keys.find(|key| *key != "folder")
}

/// The SSH `login` as `conn` may show it: masked with a flagged field. Otherwise a `:` in it can
/// only come from the user's own SSH config, and the text stays.
#[doc(hidden)]
pub fn login_shown<'a>(conn: &ConnectionConfig, login: &'a str) -> Cow<'a, str> {
    match first_flagged(conn) {
        Some(_) => Cow::Owned(shown_login(login)),
        None => Cow::Borrowed(login),
    }
}

impl ConnectCause {
    /// The cause in fixed words, or `other` when it is not known.
    pub(crate) fn sentence(self, other: &'static str) -> Cow<'static, str> {
        Cow::Borrowed(match self {
            ConnectCause::Other => other,
            ConnectCause::TimedOut { after } => {
                let secs = after.as_secs();
                return Cow::Owned(format!("the server did not answer within {secs} s."));
            }
            ConnectCause::HostNotFound => "the host was not found.",
            ConnectCause::NothingListens => "nothing accepts connections there.",
            ConnectCause::LoginRefused => "the server refused the login.",
            ConnectCause::NoDatabase => "the database does not exist.",
            ConnectCause::TooManyConnections => "the server has too many connections.",
            ConnectCause::SshSettings => SSH_SETTINGS,
        })
    }
}

impl ConnectError {
    /// The cause this error names, for a wrapper that puts it into an error of its own.
    #[cfg(any(test, feature = "mongodb", feature = "dynamodb"))]
    pub(crate) fn cause(&self) -> ConnectCause {
        match self {
            ConnectError::Open { cause, .. }
            | ConnectError::SshConnect { cause, .. }
            | ConnectError::SshTunnel { cause, .. }
            | ConnectError::ProxyConnect { cause, .. } => *cause,
            ConnectError::Refused { .. } => ConnectCause::NothingListens,
            ConnectError::NotFound { .. }
            | ConnectError::Tls { .. }
            | ConnectError::TlsFile { .. }
            | ConnectError::InvalidTimeout { .. }
            | ConnectError::Unsupported { .. }
            | ConnectError::LoginInField { .. }
            | ConnectError::SshAuth { .. }
            | ConnectError::SshUnsupported { .. }
            | ConnectError::SshHostKeyUnknown { .. }
            | ConnectError::SshHostKeyChanged { .. }
            | ConnectError::SshPromptUnavailable { .. }
            | ConnectError::SshPromptCancelled { .. }
            | ConnectError::SshPromptTimedOut { .. }
            | ConnectError::ProxyAuth { .. }
            | ConnectError::AiAccess { .. } => ConnectCause::Other,
        }
    }

    /// This error as `conn` may show it: unchanged, or, with a flagged field, its kind and address
    /// with fixed words in place of its message. Every variant is built anew and each field named,
    /// so a new one does not compile until it says what it may show.
    pub(crate) fn withheld(self, conn: &ConnectionConfig) -> ConnectError {
        let Some(field) = first_flagged(conn) else {
            return self;
        };
        let because = because(field);
        let say = |what: &str| format!("{what} {because}");
        let failed = || say(COULD_NOT_CONNECT);
        let told = |cause: ConnectCause| say(&cause.sentence(COULD_NOT_CONNECT));
        let unable = || say("the connection needs something Dbento can't do.");
        match self {
            ConnectError::NotFound { path } => ConnectError::NotFound {
                path: file_shown(conn, &path),
            },
            ConnectError::Open { message, cause } => {
                drop(message);
                ConnectError::Open {
                    message: told(cause),
                    cause,
                }
            }
            ConnectError::Refused { address, message } => {
                drop(message);
                ConnectError::Refused {
                    address: address_shown(FieldKind::Host, &address),
                    message: told(ConnectCause::NothingListens),
                }
            }
            ConnectError::Tls { host, message } => {
                drop(message);
                ConnectError::Tls {
                    host: host_shown(conn, &host),
                    message: failed(),
                }
            }
            ConnectError::TlsFile {
                host,
                setting,
                path,
                reason,
            } => {
                drop(reason);
                ConnectError::TlsFile {
                    host: host_shown(conn, &host),
                    setting,
                    path: path_shown(&path),
                    reason: say("the file could not be used."),
                }
            }
            ConnectError::InvalidTimeout { timeout } => ConnectError::InvalidTimeout { timeout },
            ConnectError::Unsupported { reason } => {
                drop(reason);
                ConnectError::Unsupported { reason: unable() }
            }
            ConnectError::LoginInField { field } => ConnectError::LoginInField { field },
            ConnectError::SshConnect {
                address,
                message,
                cause,
            } => {
                drop(message);
                ConnectError::SshConnect {
                    address: address_shown(FieldKind::SshHost, &address),
                    message: told(cause),
                    cause,
                }
            }
            ConnectError::SshAuth {
                message,
                hop,
                missing,
            } => {
                drop(message);
                let place =
                    hop.map_or_else(String::new, |(n, m)| format!("on jump host {n} of {m}, "));
                let mut message = format!("{place}the {}", why_withheld(field));
                let advice: Vec<String> = missing
                    .iter()
                    .map(|flag| crate::ssh::how_to_store(conn.secret_owner(), hop, flag))
                    .collect();
                if !advice.is_empty() {
                    message.push(' ');
                    message.push_str(&advice.join(". "));
                }
                ConnectError::SshAuth {
                    message,
                    hop,
                    missing,
                }
            }
            ConnectError::SshUnsupported { message } => {
                drop(message);
                ConnectError::SshUnsupported { message: unable() }
            }
            ConnectError::SshHostKeyUnknown { host, port, key } => {
                ConnectError::SshHostKeyUnknown {
                    host: shown(FieldKind::SshHost, &host).into_owned(),
                    port,
                    key: key.shown_for(conn),
                }
            }
            ConnectError::SshHostKeyChanged {
                host,
                port,
                fingerprint,
                file,
                line,
                problem,
            } => ConnectError::SshHostKeyChanged {
                host: shown(FieldKind::SshHost, &host).into_owned(),
                port,
                fingerprint,
                file,
                line,
                problem,
            },
            ConnectError::SshTunnel { message, cause } => {
                drop(message);
                let refused = "the SSH server would not open the way to the database.";
                ConnectError::SshTunnel {
                    message: say(&cause.sentence(refused)),
                    cause,
                }
            }
            ConnectError::SshPromptUnavailable { login, hop, tried } => {
                drop(tried);
                ConnectError::SshPromptUnavailable {
                    login: shown_login(&login),
                    hop,
                    tried: String::new(),
                }
            }
            ConnectError::ProxyConnect {
                address,
                message,
                cause,
            } => {
                drop(message);
                ConnectError::ProxyConnect {
                    address: address_shown(FieldKind::Host, &address),
                    message: told(cause),
                    cause,
                }
            }
            ConnectError::ProxyAuth { address } => ConnectError::ProxyAuth {
                address: address_shown(FieldKind::Host, &address),
            },
            ConnectError::SshPromptCancelled { login, hop } => ConnectError::SshPromptCancelled {
                login: shown_login(&login),
                hop,
            },
            ConnectError::SshPromptTimedOut { login, hop } => ConnectError::SshPromptTimedOut {
                login: shown_login(&login),
                hop,
            },
            ConnectError::AiAccess { error } => ConnectError::AiAccess {
                error: error.withheld(field),
            },
        }
    }
}

/// The host of a TLS error, which on MongoDB is its whole `uri`, whose hosts may stay.
fn host_shown(conn: &ConnectionConfig, host: &str) -> String {
    let kind = if conn.engine() == Engine::Mongodb {
        FieldKind::Uri
    } else {
        FieldKind::Host
    };
    shown(kind, host).into_owned()
}

/// `host:port` with only the host judged, so the port stays readable.
fn address_shown(kind: FieldKind, address: &str) -> String {
    match address.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{}:{port}", shown(kind, host))
        }
        _ => shown(kind, address).into_owned(),
    }
}

fn path_shown(path: &Path) -> PathBuf {
    if shown(FieldKind::Path, &path.to_string_lossy()) == WITHHELD {
        return PathBuf::from(WITHHELD);
    }
    path.to_path_buf()
}

/// The database file of `conn`. Joining it to the workspace may have dropped a slash that marks
/// a URL, so the path as written decides too.
fn file_shown(conn: &ConnectionConfig, path: &Path) -> PathBuf {
    let flagged = |written| shown(FieldKind::Path, written) == WITHHELD;
    if conn.written_path().is_some_and(flagged) {
        return PathBuf::from(WITHHELD);
    }
    path_shown(path)
}

#[cfg(test)]
mod tests;
