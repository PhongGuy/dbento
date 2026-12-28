//! What a dialog hands to a query tab, and why the shell may refuse to open it.

use dbento_core::ConnectionConfig;

/// SQL a dialog wrote for one connection, and that connection as it was when the dialog opened.
#[derive(Debug, Clone)]
pub struct HandOver {
    /// The connection the SQL was written for, with its settings at that time.
    pub config: ConnectionConfig,
    /// The text the tab opens with.
    pub sql: String,
    /// Whether to run it at once, rather than only open it.
    pub run: bool,
}

/// Why nothing opened. All but `NoTab` carry the connection's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandOverRefused {
    /// No connection has that name any more.
    Gone(String),
    /// The connection is read-only now.
    ReadOnly(String),
    /// A session on that name would no longer be the same one.
    Changed(String),
    /// The connection opens transactions in another way now.
    Mode(String),
    /// The window is closing.
    NoTab,
}

impl std::fmt::Display for HandOverRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone(name) => write!(
                f,
                "{name} is no longer in this workspace, so nothing was opened."
            ),
            Self::ReadOnly(name) => write!(f, "{name} is now read-only, so nothing was opened."),
            Self::Changed(name) => write!(
                f,
                "The settings of {name} changed while this was open. Close this and start again."
            ),
            Self::Mode(name) => write!(
                f,
                "The transaction mode of {name} changed while this was open. Close this and start again."
            ),
            Self::NoTab => f.write_str("No tab could be opened."),
        }
    }
}

impl std::error::Error for HandOverRefused {}

/// Whether `now`, the connection of that name today, is still the one `then` describes.
/// `locked` is whether the explorer shows it as read-only.
pub fn check(
    then: &ConnectionConfig,
    now: Option<&ConnectionConfig>,
    locked: bool,
) -> Result<(), HandOverRefused> {
    let name = || then.name().to_owned();
    let Some(now) = now else {
        return Err(HandOverRefused::Gone(name()));
    };
    // Read-only is part of what `same_session` compares, so it goes first to name the reason.
    if locked || now.read_only() {
        return Err(HandOverRefused::ReadOnly(name()));
    }
    if !then.same_session(now) {
        return Err(HandOverRefused::Changed(name()));
    }
    if then.transaction_mode() != now.transaction_mode() {
        return Err(HandOverRefused::Mode(name()));
    }
    Ok(())
}
