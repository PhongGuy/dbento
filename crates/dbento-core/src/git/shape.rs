//! Whether the workspace paths on disk are still the plain folders and files git holds. Git
//! itself reads through a link and takes a folder replaced by a file for a delete.

use std::collections::BTreeSet;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use tempfile::TempPath;

use super::commit::local;
use super::{GitOptions, SyncError};

/// One file git holds, or is about to.
pub(super) struct Held {
    /// The path relative to the workspace, `/`-separated, as git's bytes.
    pub(super) path: Vec<u8>,
    /// Whether git holds it as a file, and not as a link or a repository.
    regular: bool,
}

impl Held {
    /// A regular file at `path`.
    pub(super) fn file(path: Vec<u8>) -> Held {
        Held {
            path,
            regular: true,
        }
    }

    /// Whether this is `root` itself or lies below it.
    pub(super) fn is_at(&self, root: &str) -> bool {
        self.path
            .strip_prefix(root.as_bytes())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
    }
}

/// The files of `roots` that `HEAD` holds, or the index before the first commit.
pub(super) fn held(
    dir: &Path,
    roots: &[&str],
    has_head: bool,
    opts: &GitOptions,
) -> Result<Vec<Held>, SyncError> {
    let list: &[&str] = if has_head {
        &["ls-tree", "-r", "-z", "HEAD", "--"]
    } else {
        &["ls-files", "-s", "-z", "--"]
    };
    // Both print the mode first and the path after a tab.
    Ok(paths(&local(&[list, roots].concat(), dir, opts)?)
        .filter_map(|entry| {
            let tab = entry.iter().position(|&b| b == b'\t')?;
            Some(Held {
                path: entry[tab + 1..].to_vec(),
                regular: entry.starts_with(b"100"),
            })
        })
        .collect())
}

/// Refuses when a folder above one of `held` is a link, a file or unreadable, naming the
/// shallowest, or when a regular file of `held` is neither that now nor, below a root, a folder
/// that took its place. What is gone is fine.
pub(super) fn check_shapes(dir: &Path, held: &[Held]) -> Result<(), SyncError> {
    let folders: BTreeSet<(usize, &[u8])> = held.iter().flat_map(|h| folders_of(&h.path)).collect();
    for (_, folder) in folders {
        if !missing_or_readable(&on_disk(dir, folder)) {
            return Err(SyncError::UnusableFolder {
                path: String::from_utf8_lossy(folder).into_owned(),
            });
        }
    }
    for file in held.iter().filter(|h| h.regular) {
        let at = on_disk(dir, &file.path);
        // Git would take a repository in the file's place for a submodule.
        let folder_of_files = || {
            file.path.contains(&b'/') && at.is_dir() && at.join(".git").symlink_metadata().is_err()
        };
        let linked = at
            .symlink_metadata()
            .is_ok_and(|meta| !meta.is_file() && (meta.is_symlink() || !folder_of_files()));
        if linked {
            return Err(linked_file(&file.path));
        }
    }
    Ok(())
}

/// The paths of `changed` a commit has to name. It cannot name a file whose place a folder took,
/// but naming a file in that folder replaces it; with none there, the folder is refused.
pub(super) fn to_name<'a>(dir: &Path, changed: &'a [u8]) -> Result<Vec<&'a [u8]>, SyncError> {
    let mut named = Vec::new();
    for path in paths(changed) {
        let folder = on_disk(dir, path)
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_dir());
        if !folder {
            named.push(path);
        } else if !paths(changed).any(|p| folders_of(p).any(|(_, above)| above == path)) {
            return Err(linked_file(path));
        }
    }
    Ok(named)
}

fn linked_file(path: &[u8]) -> SyncError {
    SyncError::LinkedFile {
        path: String::from_utf8_lossy(path).into_owned(),
    }
}

/// Every folder above `path` within the workspace, with its depth.
fn folders_of(path: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    let slashes = path.iter().enumerate().filter(|&(_, &b)| b == b'/');
    slashes
        .enumerate()
        .map(|(depth, (at, _))| (depth, &path[..at]))
}

/// Whether nothing is at `path`, or a folder, not a link, whose files can be listed and seen.
pub(super) fn missing_or_readable(path: &Path) -> bool {
    match path.symlink_metadata() {
        // Listing needs one permission and seeing the files another, which `.` needs too.
        Ok(meta) => {
            meta.is_dir() && path.read_dir().is_ok() && path.join(".").symlink_metadata().is_ok()
        }
        Err(e) => e.kind() == ErrorKind::NotFound,
    }
}

/// Whether `path` is a regular file that no link leads to.
pub(super) fn is_plain_file(dir: &Path, path: &[u8]) -> bool {
    let is = |path: &[u8], what: fn(&std::fs::Metadata) -> bool| {
        on_disk(dir, path)
            .symlink_metadata()
            .is_ok_and(|meta| what(&meta))
    };
    is(path, std::fs::Metadata::is_file)
        && folders_of(path).all(|(_, folder)| is(folder, std::fs::Metadata::is_dir))
}

/// The NUL-ended paths in `out`.
pub(super) fn paths(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|&b| b == 0).filter(|p| !p.is_empty())
}

/// `paths` in a temporary file for `--pathspec-from-file`, since a command line has room for
/// only so many.
pub(super) fn pathspec_file<'a>(
    paths: impl IntoIterator<Item = &'a [u8]>,
) -> Result<TempPath, SyncError> {
    let mut file = tempfile::NamedTempFile::new()?;
    for path in paths {
        file.write_all(path)?;
        file.write_all(b"\0")?;
    }
    file.flush()?;
    Ok(file.into_temp_path())
}

/// Where git's `path` is on disk.
fn on_disk(dir: &Path, path: &[u8]) -> PathBuf {
    #[cfg(unix)]
    let path = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path);
    #[cfg(not(unix))]
    let path = &*String::from_utf8_lossy(path);
    dir.join(path)
}
