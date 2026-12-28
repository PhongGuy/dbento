//! The one step of a pull that changes the folder: from the branch's tip to a finished commit.
//! A ref names that commit while git works, so a landing that stopped halfway can be undone.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use super::commit::{failed, local, rev, unexpected, with_paths};
use super::shape::{Spot, folders_of, on_disk, paths, pathspec_file, spot, under};
use super::way::refusal;
use super::{GitError, GitOptions, SyncError, run};
use crate::file_look::Look;

/// Names the commit being landed; it is gone once the landing is over.
const JOURNAL: &str = "refs/dbento/landing";

/// What a commit holds at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    repository: bool,
    pub(super) id: String,
}

/// One path two commits hold differently; `None` where one does not have it.
#[derive(Debug)]
pub(super) struct Change {
    /// The path relative to the workspace, `/`-separated, as git's bytes.
    pub(super) path: Vec<u8>,
    pub(super) old: Option<Entry>,
    pub(super) new: Option<Entry>,
}

/// The paths that differ between commits `from` and `to`, sorted, a rename as a delete and an
/// add.
pub(super) fn changes(
    dir: &Path,
    from: &str,
    to: &str,
    opts: &GitOptions,
) -> Result<Vec<Change>, SyncError> {
    let out = local(
        &["diff-tree", "-r", "-z", "--no-renames", from, to],
        dir,
        opts,
    )?;
    let mut parts = paths(&out);
    let mut all = Vec::new();
    // Each is `:<old mode> <new mode> <old id> <new id> <letter>`, then the path.
    while let (Some(about), Some(path)) = (parts.next(), parts.next()) {
        let about = String::from_utf8_lossy(about);
        let fields: Vec<&str> = about.trim_start_matches(':').split(' ').collect();
        let [old_mode, new_mode, old_id, new_id, _] = fields[..] else {
            return Err(unexpected(&format!("diff-tree: {about}")));
        };
        let entry = |mode: &str, id: &str| {
            (mode != "000000").then(|| Entry {
                repository: mode == "160000",
                id: id.to_owned(),
            })
        };
        all.push(Change {
            path: path.to_vec(),
            old: entry(old_mode, old_id),
            new: entry(new_mode, new_id),
        });
    }
    Ok(all)
}

/// Moves the branch and the folder from commit `from`, its tip, to `to`, which descends from it.
/// Refuses, with nothing touched, over an unsaved change (`Unsaved`) or a file git does not hold
/// (`InTheWay`) where the two commits differ. After any other error the folder is back at `from`,
/// or [`undo_landing`] still has to put it there. A cancel does not stop it.
pub(crate) fn land(dir: &Path, from: &str, to: &str, opts: &GitOptions) -> Result<(), SyncError> {
    // Looked at before the journal exists: an undo could not tell an empty file of the user's
    // from one git had only begun to write.
    refusal(dir, from, to, opts)?;
    let steady = &steady(opts);
    if let Err(e) = local(&["update-ref", JOURNAL, to], dir, steady) {
        // Git may have failed after it wrote the ref, and nothing has begun yet.
        let _ = forget(dir, steady);
        return Err(e);
    }
    let merge = [
        "merge",
        "-q",
        "--ff-only",
        "--no-autostash",
        "--no-verify-signatures",
        "--no-overwrite-ignore",
        to,
    ];
    let merged = local(&merge, dir, steady);
    // Only the branch tells whether it landed: git can be stopped just after it moved it.
    match (merged, undo_landing(dir, opts)) {
        (_, Ok(true)) | (Ok(_), Err(_)) => Ok(()),
        (Ok(_), Ok(false)) => Err(unexpected("merge left the branch where it was")),
        (Err(e @ SyncError::Git(GitError::Failed { .. })), Ok(false)) => {
            // Something of the user's may have come in the way since the first look.
            Err(match refusal(dir, from, to, opts) {
                Err(why @ (SyncError::Unsaved { .. } | SyncError::InTheWay { .. })) => why,
                _ => e,
            })
        }
        (Err(e), _) => Err(e),
    }
}

/// Settles a landing that did not finish: every path git had begun to change gets the branch's
/// version back, and any other content is the user's and stays. Returns whether the last landing
/// had in fact reached the branch; without one it does nothing. An error leaves it to be called
/// again, and nothing may be saved before it succeeds. A cancel does not stop it.
pub(crate) fn undo_landing(dir: &Path, opts: &GitOptions) -> Result<bool, SyncError> {
    let opts = &steady(opts);
    let Some(to) = rev(dir, JOURNAL, opts)? else {
        return Ok(false);
    };
    let head = rev(dir, "HEAD", opts)?.ok_or_else(|| unexpected("HEAD names no commit"))?;
    let ancestor = ["merge-base", "--is-ancestor", &to, &head];
    let out = run::git(&ancestor, dir, run::Reach::Local, opts)?;
    let landed = match out.status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => return Err(failed(&ancestor, out.stderr)),
    };
    if !landed {
        put_back(dir, &head, &to, opts)?;
    }
    forget(dir, opts)?;
    Ok(landed)
}

fn forget(dir: &Path, opts: &GitOptions) -> Result<(), SyncError> {
    local(&["update-ref", "-d", JOURNAL], dir, opts).map(drop)
}

/// `opts` for a step that has to finish: no cancel, and the longer time limit.
fn steady(opts: &GitOptions) -> GitOptions {
    GitOptions {
        cancel: None,
        timeout: opts.network_timeout,
        ..opts.clone()
    }
}

/// Undoes what a stopped landing of `to` on `head` did to the index and the files.
fn put_back(dir: &Path, head: &str, to: &str, opts: &GitOptions) -> Result<(), SyncError> {
    let changes = changes(dir, head, to, opts)?;
    if changes.is_empty() {
        return Ok(());
    }
    // First, because it fails while a landing that outlived its Dbento still holds the index.
    let list = pathspec_file(changes.iter().map(|c| c.path.as_slice()))?;
    local(&with_paths(&["reset", "-q", "HEAD"], &list), dir, opts)?;
    if rev(dir, "HEAD", opts)?.as_deref() != Some(head) {
        return Err(unexpected("the branch moved while a pull was undone"));
    }
    let scratch = tempfile::tempdir()?;
    let not_theirs = differing(dir, to, scratch.path().join("theirs"), opts)?;
    let not_mine = differing(dir, head, scratch.path().join("mine"), opts)?;
    // A file git wrote is the team's text or, cut short, the start of either side's.
    let git_wrote = |c: &Change| -> Result<bool, SyncError> {
        if c.new.is_some() && !not_theirs.contains(&c.path) {
            return Ok(true);
        }
        for (commit, entry) in [(to, &c.new), (head, &c.old)] {
            if entry.as_ref().is_some_and(|e| !e.repository)
                && is_start_of(dir, &c.path, commit, opts)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    };
    // What only the team has goes first, since it may stand where a file of mine belongs.
    for c in changes.iter().filter(|c| c.old.is_none()) {
        if spot(dir, &c.path)? == Spot::File && git_wrote(c)? {
            fs::remove_file(on_disk(dir, &c.path))?;
        }
    }
    let mut back = Vec::new();
    for c in changes.iter().filter(|c| c.old.is_some()) {
        if spot(dir, &c.path)? == Spot::Folder {
            drop_empty_folders(dir, &c.path, &changes)?;
        }
        let restore = match spot(dir, &c.path)? {
            Spot::Missing => true,
            Spot::File => not_mine.contains(&c.path) && git_wrote(c)?,
            Spot::Folder | Spot::Other => false,
        };
        if restore {
            back.push(c.path.as_slice());
        }
    }
    if !back.is_empty() {
        let list = pathspec_file(back)?;
        local(&with_paths(&["checkout", "-q", head], &list), dir, opts)?;
    }
    Ok(())
}

/// The paths of commit `tree` whose file on disk is missing or another, by way of a throwaway
/// index at `index`.
fn differing(
    dir: &Path,
    tree: &str,
    index: PathBuf,
    opts: &GitOptions,
) -> Result<HashSet<Vec<u8>>, SyncError> {
    let opts = &GitOptions {
        index: Some(index),
        ..opts.clone()
    };
    local(&["read-tree", tree], dir, opts)?;
    local(&["update-index", "-q", "--refresh"], dir, opts)?;
    let out = local(&["diff-files", "--name-only", "-z"], dir, opts)?;
    Ok(paths(&out).map(<[u8]>::to_vec).collect())
}

/// Whether the file at `path` is `commit`'s, as git writes it to disk, or only its beginning.
fn is_start_of(
    dir: &Path,
    path: &[u8],
    commit: &str,
    opts: &GitOptions,
) -> Result<bool, SyncError> {
    let mut spec = OsString::from(format!("{commit}:"));
    spec.push(on_disk(Path::new(""), path));
    let whole = local(
        &[OsStr::new("cat-file"), OsStr::new("--filters"), &spec],
        dir,
        opts,
    )?;
    let mut found = Vec::new();
    Look::regular(&on_disk(dir, path))?
        .take(whole.len() as u64 + 1)
        .read_to_end(&mut found)?;
    Ok(whole.starts_with(&found))
}

/// Removes the folder at `path` and those the landing made in it, as far as they are empty.
fn drop_empty_folders(dir: &Path, path: &[u8], changes: &[Change]) -> Result<(), SyncError> {
    let mut made: Vec<&[u8]> = changes
        .iter()
        .filter(|c| c.new.is_some() && under(&c.path, path))
        .flat_map(|c| folders_of(&c.path).map(|(_, folder)| folder))
        .filter(|folder| under(folder, path))
        .collect();
    made.push(path);
    made.sort_unstable_by_key(|folder| std::cmp::Reverse(folder.len()));
    made.dedup();
    for folder in made {
        if spot(dir, folder)? == Spot::Folder {
            match fs::remove_dir(on_disk(dir, folder)) {
                Err(e) if e.kind() != io::ErrorKind::DirectoryNotEmpty => return Err(e.into()),
                _ => {}
            }
        }
    }
    Ok(())
}
