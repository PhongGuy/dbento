//! What a connection really reaches, beyond what its configuration says.

use std::fmt;
use std::path::Path;

use crate::ConnectionConfig;
use crate::session::withheld::login_shown;
use dbento_workspace::file_look::EngineHold;

#[cfg(test)]
mod tests;

/// The identity of one file on this machine. It outlives a save in place and a rename, and a file
/// put where another one was has a different one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileId(String);

impl FileId {
    /// The identity as text, for hashing.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The identity of the file at `path`, symlinks followed, or `None` when it cannot be read. Blocks.
/// Never opens the file: closing a second descriptor in this process would drop the POSIX locks
/// SQLite and DuckDB hold on it.
#[cfg(unix)]
pub(crate) fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    use std::time::UNIX_EPOCH;

    let meta = std::fs::metadata(path).ok()?;
    // A removed file's inode is often given to the next one, so the creation time tells them
    // apart where the filesystem keeps it.
    let created = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or_else(|| "-".to_owned(), |d| d.as_nanos().to_string());
    Some(FileId(format!(
        "unix:{}:{}:{created}",
        meta.dev(),
        meta.ino()
    )))
}

/// The identity of the file at `path`, symlinks followed, or `None` when it cannot be read. Blocks.
/// The creation time is left out: NTFS gives a new file the time of one just removed at its name.
#[cfg(windows)]
pub(crate) fn file_id(path: &Path) -> Option<FileId> {
    let id = match file_id::get_file_id(path).ok()? {
        file_id::FileId::Inode {
            device_id,
            inode_number,
        } => format!("inode:{device_id}:{inode_number}"),
        file_id::FileId::LowRes {
            volume_serial_number,
            file_index,
        } => format!("low:{volume_serial_number}:{file_index}"),
        file_id::FileId::HighRes {
            volume_serial_number,
            file_id,
        } => format!("high:{volume_serial_number}:{file_id}"),
    };
    Some(FileId(id))
}

/// Runs `open` on the file at `path` and returns the identity of the file it opened, or `None` when
/// that identity changed around the open or cannot be read. Blocks. The caller keeps `hold` until
/// the connection is closed; asking for it here is what makes every engine open take one.
pub(crate) fn opened<T, E>(
    path: &Path,
    _hold: &EngineHold,
    open: impl FnOnce() -> Result<T, E>,
) -> Result<(T, Option<FileId>), E> {
    // The engine opens by path, so only the same identity on both sides of its open is proof of
    // which file it holds.
    let before = file_id(path);
    let value = open()?;
    let after = file_id(path);
    Ok((value, before.filter(|b| after.as_ref() == Some(b))))
}

/// The SSH servers a tunnel signed in to, as it reached them. It has no `Debug`, since a
/// ProxyCommand may hold a password.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct SshRoute {
    /// Each jump host as `user@host:port`, outermost first.
    pub(crate) hops: Vec<String>,
    /// The SSH server the database is reached from, as `user@host:port`.
    pub(crate) server: String,
    /// The expanded command that dials the first server.
    pub(crate) proxy_command: Option<String>,
}

impl SshRoute {
    /// The way as the user reads it, a flagged login withheld. A command is only said to be there:
    /// this text goes to the AI.
    pub(crate) fn shown(&self, conn: &ConnectionConfig) -> String {
        let command = self
            .proxy_command
            .as_ref()
            .map(|_| "a ProxyCommand".to_owned());
        let logins = self.hops.iter().chain([&self.server]);
        let stops: Vec<String> = command
            .into_iter()
            .chain(logins.map(|login| login_shown(conn, login).into_owned()))
            .collect();
        stops.join(", ")
    }
}

/// Who signs an AWS connection's calls. It has no `Debug`, since it names an account or a key.
#[cfg(feature = "dynamodb")]
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) enum AwsWho {
    /// The access key id: long-lived keys, or session keys that tell nothing better.
    Key(String),
    /// The account id behind session keys, which stays the same when they are refreshed.
    Account(String),
    /// Session keys that expire and name no account, so a switch of account cannot be noticed.
    Rotating,
}

#[cfg(feature = "dynamodb")]
impl AwsWho {
    /// Who signs with `credentials`. Of the session token only its presence counts, and the secret
    /// key is never read.
    pub(crate) fn of(credentials: &aws_credential_types::Credentials) -> AwsWho {
        let key = || AwsWho::Key(credentials.access_key_id().to_owned());
        if credentials.session_token().is_none() {
            return key();
        }
        // A refresh swaps the key, so the account comes first. Without one, a key that never
        // expires is still a stable name, and one that does is not.
        let account = credentials.account_id().map(|a| a.as_str());
        match account.filter(|a| !a.trim().is_empty()) {
            Some(account) => AwsWho::Account(account.to_owned()),
            None if credentials.expiry().is_none() => key(),
            None => AwsWho::Rotating,
        }
    }
}

/// What one session really reached, as its driver found it when it connected. Opaque: it can only
/// be turned into an approval target, and its `Debug` shows nothing.
#[derive(Clone, Default)]
pub struct SessionReached {
    /// The database file the session has open; `None` on other engines, and when it is not known.
    pub(crate) file: Option<FileId>,
    /// The way its tunnel took; `None` without one, and when it is not known.
    pub(crate) route: Option<SshRoute>,
    /// The region a DynamoDB session signs for, and who signs; `None` on other engines.
    #[cfg(feature = "dynamodb")]
    pub(crate) aws: Option<(String, AwsWho)>,
}

impl SessionReached {
    /// The region the session signs for, when it is a DynamoDB one that could tell.
    pub(crate) fn region(&self) -> Option<&str> {
        #[cfg(feature = "dynamodb")]
        return self.aws.as_ref().map(|(region, _)| region.as_str());
        #[cfg(not(feature = "dynamodb"))]
        None
    }
}

impl fmt::Debug for SessionReached {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionReached").finish_non_exhaustive()
    }
}
