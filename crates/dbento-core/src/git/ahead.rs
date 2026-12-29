//! Which repositories inside the workspace a save takes: one whose checkout is behind or beside
//! the commit the team has would undo the team's move, and theirs would undo mine again.

use std::path::Path;

use super::commit::{local, with_paths};
use super::shape::{Held, is_repository, on_disk, pathspec_file};
use super::{GitOptions, SyncError, run};

/// A repository the index holds, by the commit id it has there.
pub(super) struct Indexed {
    pub(super) path: Vec<u8>,
    pub(super) id: String,
}

impl Indexed {
    /// Reads an entry of `ls-files -v -s -z`; `None` for anything but a repository.
    pub(super) fn read(entry: &[u8]) -> Option<Indexed> {
        let tab = entry.iter().position(|&b| b == b'\t')?;
        let about = String::from_utf8_lossy(&entry[..tab]);
        let mut fields = about.split(' ').skip(1);
        (fields.next() == Some("160000")).then_some(())?;
        Some(Indexed {
            path: entry[tab + 1..].to_vec(),
            id: fields.next()?.to_owned(),
        })
    }
}

/// The paths of `repositories` that a save must leave as the index has them.
pub(super) fn not_ahead(
    dir: &Path,
    repositories: Vec<Indexed>,
    opts: &GitOptions,
) -> Result<Vec<Vec<u8>>, SyncError> {
    let mut left = Vec::new();
    for Indexed { path, id } in repositories {
        if !goes(dir, &path, &id, opts)? {
            left.push(path);
        }
    }
    Ok(left)
}

/// Stages every change below `roots`, plain names git holds something of, but for `left_out`.
pub(super) fn add_known(
    dir: &Path,
    roots: &[&str],
    left_out: &[Vec<u8>],
    opts: &GitOptions,
) -> Result<(), SyncError> {
    if left_out.is_empty() {
        let update = [&["add", "-u", "--"], roots].concat();
        return local(&update, dir, opts).map(drop);
    }
    let except = left_out
        .iter()
        .map(|path| [b":(exclude,literal)", path.as_slice()].concat());
    let list: Vec<Vec<u8>> = roots
        .iter()
        .map(|root| root.as_bytes().to_vec())
        .chain(except)
        .collect();
    let list = pathspec_file(list.iter().map(Vec::as_slice))?;
    // Every other call takes such a pattern for a name.
    let update = with_paths(&["--no-literal-pathspecs", "add", "-u"], &list);
    local(&update, dir, opts).map(drop)
}

/// `named` without the repositories that are not ahead of what `held` has of them, though a newer
/// commit may be staged by hand: git would commit the one checked out in its place.
pub(super) fn without_older<'a>(
    dir: &Path,
    held: &[Held],
    mut named: Vec<&'a [u8]>,
    opts: &GitOptions,
) -> Result<Vec<&'a [u8]>, SyncError> {
    for h in held {
        if let Some(id) = &h.commit
            && named.contains(&h.path.as_slice())
            && !goes(dir, &h.path, id, opts)?
        {
            named.retain(|path| *path != h.path);
        }
    }
    Ok(named)
}

/// Whether a save may take what is at `path`, where commit `id` was: a checkout that descends from
/// it, or anything that is no repository any more.
fn goes(dir: &Path, path: &[u8], id: &str, opts: &GitOptions) -> Result<bool, SyncError> {
    let at = on_disk(dir, path);
    let is_folder = at.symlink_metadata().is_ok_and(|meta| meta.is_dir());
    if !is_folder || !is_repository(&at) {
        return Ok(true);
    }
    let ancestor = ["merge-base", "--is-ancestor", id, "HEAD"];
    let out = run::git(&ancestor, &at, run::Reach::Local, opts)?;
    // A commit it does not know, or no commit at all, tells of no move forward.
    Ok(out.status.success())
}
