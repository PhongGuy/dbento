//! Whether the workspace paths on disk are still the plain folders and files git holds. Git
//! itself reads through a link and takes a folder replaced by a file for a delete.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use tempfile::TempPath;

use super::commit::local;
use super::{Found, GitOptions, SyncError};

/// The root files, whose place no folder may take.
const ROOT_FILES: [&[u8]; 2] = [b"dbento.toml", b".gitignore"];

/// What a commit holds a path as.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Link,
    /// The commit id of a repository in that folder.
    Repository,
}

/// The ids git gives a file without a single byte, in a SHA-1 and in a SHA-256 repository.
const EMPTY: [&str; 2] = [
    "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
    "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813",
];

/// Whether `id` is that of a file of 0 bytes.
pub(super) fn is_empty_id(id: &str) -> bool {
    EMPTY.contains(&id)
}

/// One path a commit holds.
pub(super) struct Held {
    /// The path relative to the workspace, `/`-separated, as git's bytes.
    pub(super) path: Vec<u8>,
    /// The git id of what the commit has there.
    pub(super) id: String,
    /// Whether the commit has 0 bytes there.
    pub(super) empty: bool,
    kind: Kind,
}

impl Held {
    /// Whether this is a repository's commit id rather than a file.
    pub(super) fn is_repository(&self) -> bool {
        self.kind == Kind::Repository
    }

    /// Whether this is a file's own text rather than a link's or a repository's.
    pub(super) fn is_file(&self) -> bool {
        self.kind == Kind::File
    }
}

/// What commit `commit` holds at or below `roots`.
pub(super) fn held(
    dir: &Path,
    commit: &str,
    roots: &[&str],
    opts: &GitOptions,
) -> Result<Vec<Held>, SyncError> {
    let list = ["ls-tree", "-r", "-z", commit, "--"];
    // Each entry is the mode, the type and the id with a space between, a tab and the path.
    Ok(paths(&local(&[&list, roots].concat(), dir, opts)?)
        .filter_map(|entry| {
            let tab = entry.iter().position(|&b| b == b'\t')?;
            let kind = match entry.get(..3)? {
                b"120" => Kind::Link,
                b"160" => Kind::Repository,
                _ => Kind::File,
            };
            let id = entry[..tab].rsplit(|&b| b == b' ').next()?;
            let id = String::from_utf8_lossy(id);
            Some(Held {
                path: entry[tab + 1..].to_vec(),
                empty: is_empty_id(&id),
                id: id.into_owned(),
                kind,
            })
        })
        .collect())
}

/// Refuses when a folder above one of `held` is a link, a file or unreadable, naming the
/// shallowest, or when a file of `held` is neither that now nor, except for a root file, a
/// folder that took its place. A repository may take no other path's place. What is gone is fine.
pub(super) fn check_shapes(dir: &Path, held: &[Held]) -> Result<(), SyncError> {
    let folders: BTreeSet<(usize, &[u8])> = held.iter().flat_map(|h| folders_of(&h.path)).collect();
    for (_, folder) in folders {
        let at = on_disk(dir, folder);
        if !missing_or_readable(&at) {
            return Err(SyncError::UnusableFolder {
                path: String::from_utf8_lossy(folder).into_owned(),
                found: at.symlink_metadata().map_or(Found::Unreadable, found),
            });
        }
    }
    for Held { path, kind, .. } in held {
        let at = on_disk(dir, path);
        let Ok(meta) = at.symlink_metadata() else {
            continue;
        };
        let fits = match kind {
            Kind::Repository => true,
            Kind::File | Kind::Link if meta.is_dir() => {
                !ROOT_FILES.contains(&path.as_slice()) && !is_repository(&at)
            }
            Kind::File => meta.is_file(),
            Kind::Link => true,
        };
        if !fits {
            return Err(linked_file(path, found(meta)));
        }
    }
    Ok(())
}

/// Whether git takes the folder at `path` for a repository of its own.
pub(super) fn is_repository(path: &Path) -> bool {
    path.join(".git").symlink_metadata().is_ok()
}

/// What is left on disk of a file git holds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Left {
    /// Nothing git can commit in that name: no file, or a plain folder.
    Nothing,
    /// A regular file of 0 bytes.
    Empty,
    /// Anything else.
    Something,
}

/// What is left at `path`, told without reading a file.
pub(super) fn left(dir: &Path, path: &[u8]) -> Left {
    let at = on_disk(dir, path);
    match at.symlink_metadata() {
        Ok(meta) if meta.is_file() && meta.len() == 0 => Left::Empty,
        Ok(meta) if !meta.is_dir() || is_repository(&at) => Left::Something,
        _ => Left::Nothing,
    }
}

/// Whether something git can commit in its own name is at `path`: anything but a plain folder.
pub(super) fn is_committable(dir: &Path, path: &[u8]) -> bool {
    left(dir, path) != Left::Nothing
}

/// The paths of `changed`, which differ between `HEAD` and the index, that a commit has to name.
/// One `HEAD` does not hold is left out unless it is a regular file, though staged by hand. Git
/// cannot name a file whose place a folder took, but naming a file in that folder replaces it;
/// with none there, the folder is refused.
pub(super) fn to_name<'a>(
    dir: &Path,
    held: &[Held],
    changed: &'a [u8],
) -> Result<Vec<&'a [u8]>, SyncError> {
    let held: HashMap<&[u8], Kind> = held.iter().map(|h| (h.path.as_slice(), h.kind)).collect();
    let (old, new): (Vec<&[u8]>, Vec<&[u8]>) = paths(changed).partition(|p| held.contains_key(p));
    let mut named: Vec<&[u8]> = new.into_iter().filter(|p| is_plain_file(dir, p)).collect();
    let filled: HashSet<&[u8]> = named
        .iter()
        .flat_map(|p| folders_of(p))
        .map(|(_, folder)| folder)
        .collect();
    for path in old {
        let there = on_disk(dir, path).symlink_metadata();
        // A link would tell the team its target, and git cannot name a plain folder, but a
        // repository never stops a save.
        if held.get(path) == Some(&Kind::Repository)
            && there.as_ref().is_ok_and(|m| {
                m.is_symlink() || (m.is_dir() && !is_repository(&on_disk(dir, path)))
            })
        {
            continue;
        }
        if there.is_err() || is_committable(dir, path) {
            named.push(path);
        } else if !filled.contains(path) {
            return Err(linked_file(path, Found::Folder));
        }
    }
    Ok(named)
}

fn linked_file(path: &[u8], found: Found) -> SyncError {
    SyncError::LinkedFile {
        path: String::from_utf8_lossy(path).into_owned(),
        found,
    }
}

/// What `meta`, read without following a link, tells of.
pub(super) fn found(meta: std::fs::Metadata) -> Found {
    if meta.is_symlink() {
        Found::Link
    } else if meta.is_dir() {
        Found::Folder
    } else if meta.is_file() {
        Found::File
    } else {
        Found::Other
    }
}

/// Every folder above `path` within the workspace, with its depth.
pub(crate) fn folders_of(path: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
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

/// Refuses when something other than a regular file has taken the place of one of `paths`, which the
/// user gave to the team. One that is gone is fine.
pub(super) fn refuse_swapped<'a>(
    dir: &Path,
    paths: impl IntoIterator<Item = &'a [u8]>,
) -> Result<(), SyncError> {
    for path in paths {
        if !is_plain_file(dir, path) && spot(dir, path)? != Spot::Missing {
            // It may be a folder above it that is something else.
            let mut folders = folders_of(path).map(|(_, folder)| folder);
            let is_dir = |at: &[u8]| {
                let meta = on_disk(dir, at).symlink_metadata();
                meta.is_ok_and(|meta| meta.is_dir())
            };
            let path = folders.find(|folder| !is_dir(folder)).unwrap_or(path);
            let there = on_disk(dir, path).symlink_metadata();
            return Err(linked_file(path, there.map_or(Found::Other, found)));
        }
    }
    Ok(())
}

/// Whether `inner` is in the folder `outer`.
pub(super) fn under(inner: &[u8], outer: &[u8]) -> bool {
    inner
        .strip_prefix(outer)
        .is_some_and(|rest| rest.first() == Some(&b'/'))
}

/// What stands at a path on disk.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Spot {
    /// Nothing, or no folder to hold it.
    Missing,
    /// A regular file.
    File,
    /// A folder.
    Folder,
    /// A link, a device or the like, or a path that leads through something not a folder.
    Other,
}

/// What stands at git's `path`, no link followed.
pub(super) fn spot(dir: &Path, path: &[u8]) -> std::io::Result<Spot> {
    let look = |path: &[u8]| match on_disk(dir, path).symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(Spot::File),
        Ok(meta) if meta.is_dir() => Ok(Spot::Folder),
        Ok(_) => Ok(Spot::Other),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Spot::Missing),
        Err(e) => Err(e),
    };
    for (_, folder) in folders_of(path) {
        match look(folder)? {
            Spot::Folder => {}
            Spot::Missing => return Ok(Spot::Missing),
            Spot::File | Spot::Other => return Ok(Spot::Other),
        }
    }
    look(path)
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
pub(crate) fn on_disk(dir: &Path, path: &[u8]) -> PathBuf {
    #[cfg(unix)]
    let path = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path);
    #[cfg(not(unix))]
    let path = &*String::from_utf8_lossy(path);
    dir.join(path)
}
