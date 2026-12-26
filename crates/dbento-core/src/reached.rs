//! What a connection really reaches, beyond what its configuration says.

use std::fmt;
use std::path::Path;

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
/// that identity changed around the open or cannot be read. Blocks.
pub(crate) fn opened<T, E>(
    path: &Path,
    open: impl FnOnce() -> Result<T, E>,
) -> Result<(T, Option<FileId>), E> {
    // The engine opens by path, so only the same identity on both sides of its open is proof of
    // which file it holds.
    let before = file_id(path);
    let value = open()?;
    let after = file_id(path);
    Ok((value, before.filter(|b| after.as_ref() == Some(b))))
}

/// What one session really reached, as its driver found it when it connected. Opaque: it can only
/// be turned into an approval target, and its `Debug` shows nothing.
#[derive(Clone, Default)]
pub struct SessionReached {
    /// The database file the session has open; `None` on other engines, and when it is not known.
    pub(crate) file: Option<FileId>,
}

impl fmt::Debug for SessionReached {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionReached").finish_non_exhaustive()
    }
}
