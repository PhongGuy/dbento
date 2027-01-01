//! What of the user's own stands where a pull is about to write.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use super::commit::{is_synced, local, with_paths};
use super::land::{Change, Entry, changes};
use super::rules::is_rules;
use super::scratch::private_folder;
use super::shape::{Spot, folders_of, on_disk, paths, pathspec_file, spot};
use super::{GitOptions, SyncError};
use crate::team::{Binding, Role};

/// How many paths a message names before it counts the rest.
pub(super) const NAMED: usize = 3;

/// What SQLite adds to a database's name for the log beside it. That may hold rows the database
/// does not have yet, and beside another database it damages that.
pub(super) const LOGS: [&[u8]; 2] = [b"-wal", b"-journal"];

/// Paths to look others up against: two meet when they are equal or one is a folder holding the
/// other, as a local file `x` does against an incoming `x/y`.
pub(super) struct Spots<'a> {
    paths: HashSet<&'a [u8]>,
    folders: HashSet<&'a [u8]>,
}

impl<'a> Spots<'a> {
    pub(super) fn new(paths: impl IntoIterator<Item = &'a [u8]>) -> Spots<'a> {
        let paths: HashSet<&[u8]> = paths.into_iter().collect();
        let folders = paths.iter().flat_map(|p| folders_of(p)).map(|(_, f)| f);
        Spots {
            folders: folders.collect(),
            paths,
        }
    }

    pub(super) fn meet(&self, path: &[u8]) -> bool {
        self.paths.contains(path) || self.cross(path)
    }

    /// Whether `path` is a folder above one of these, or one of these a folder above it.
    pub(super) fn cross(&self, path: &[u8]) -> bool {
        self.folders.contains(path) || folders_of(path).any(|(_, f)| self.paths.contains(f))
    }
}

/// Fails when going from commit `from`, the branch's tip, to `to` would touch a file git does not
/// hold, ignored ones too (`InTheWay`), a database with a log beside it (`InUse`), or a change not
/// yet committed: `HeldInGit` when only git can settle it, `Unsaved` when a save will and
/// `NotSynced` when none does. A file no save takes may be missing: the team's takes its place.
/// Returns whether that changes a `.gitignore`.
pub(super) fn refusal(
    binding: &Binding,
    from: &str,
    to: &str,
    opts: &GitOptions,
) -> Result<bool, SyncError> {
    let dir = binding.dir.as_path();
    let changes = changes(dir, from, to, opts)?;
    for c in &changes {
        for ending in LOGS {
            let log = [&c.path, ending].concat();
            if spot(dir, &log)? == Spot::File {
                return Err(SyncError::InUse {
                    path: String::from_utf8_lossy(&c.path).into_owned(),
                    log: String::from_utf8_lossy(&log).into_owned(),
                });
            }
        }
    }
    let paths = in_the_way(dir, &changes, opts)?;
    if !paths.is_empty() {
        return Err(SyncError::InTheWay { paths });
    }
    let changed = Spots::new(changes.iter().map(|c| c.path.as_slice()));
    // On disk and in the index apart: a staged change can be undone on disk again. A pull moves a
    // submodule's commit but never its files, so those are always behind.
    let differ = |at: &[&str]| -> Result<Vec<Vec<u8>>, SyncError> {
        let list = [at, &["--name-only", "--no-renames", "-z", from]].concat();
        let list = local(&list, dir, opts)?;
        let meet = paths_in(&list, &changed);
        Ok(meet.map(<[u8]>::to_vec).collect())
    };
    let staged = differ(&["diff", "--cached", "--ignore-submodules=none"])?;
    let on_disk = differ(&["diff", "--ignore-submodules=all"])?;
    // A reader saves nothing.
    let saved = |path: &[u8]| binding.role == Role::Write && is_synced(path);
    let mut held: BTreeSet<Vec<u8>> = staged.into_iter().collect();
    let (mut unsaved, mut not_synced) = (BTreeSet::new(), BTreeSet::new());
    for path in on_disk {
        if held.contains(&path) {
            continue;
        }
        if saved(&path) {
            unsaved.insert(path);
        } else if spot(dir, &path)? != Spot::Missing {
            not_synced.insert(path);
        }
    }
    for path in flagged(dir, from, &changes, opts)? {
        if saved(&path) {
            held.insert(path);
        } else {
            not_synced.insert(path);
        }
    }
    let names = |paths: BTreeSet<Vec<u8>>| -> Vec<String> {
        let names = paths
            .iter()
            .map(|p| String::from_utf8_lossy(p).into_owned());
        names.collect()
    };
    // What only the user can settle comes first.
    if !held.is_empty() {
        Err(SyncError::HeldInGit { paths: names(held) })
    } else if !not_synced.is_empty() {
        let paths = names(not_synced);
        Err(SyncError::NotSynced { paths })
    } else if !unsaved.is_empty() {
        let paths = names(unsaved);
        Err(SyncError::Unsaved { paths })
    } else {
        Ok(changes.iter().any(|c| is_rules(&c.path)))
    }
}

/// The files of `from` among `changes` that the user flagged assume-unchanged or skip-worktree and
/// that are something else on disk. Git skips those, so this looks through an index without the
/// flags. Only at those: a fresh index also takes line ends git would change for an edit. A
/// missing one is left out: a sparse checkout has none.
fn flagged(
    dir: &Path,
    from: &str,
    changes: &[Change],
    opts: &GitOptions,
) -> Result<Vec<Vec<u8>>, SyncError> {
    let flagged = flags(dir, opts)?;
    let mine: Vec<&[u8]> = changes
        .iter()
        .filter(|c| c.old.is_some())
        .map(|c| c.path.as_slice())
        .filter(|path| flagged.sparse.contains(*path) || flagged.unwatched.contains(*path))
        .collect();
    // An empty list would mean every path.
    if mine.is_empty() {
        return Ok(Vec::new());
    }
    let scratch = private_folder()?;
    let aside = &opts.aside(&scratch);
    let list = pathspec_file(mine)?;
    local(&with_paths(&["reset", "-q", from], &list), dir, aside)?;
    local(&["update-index", "-q", "--refresh"], dir, aside)?;
    let out = local(&["diff-files", "--name-only", "-z"], dir, aside)?;
    let mut found = Vec::new();
    for path in paths(&out) {
        if spot(dir, path)? != Spot::Missing {
            found.push(path.to_vec());
        }
    }
    Ok(found)
}

/// The paths of the index that carry a flag.
pub(super) struct Flags {
    /// Those with skip-worktree, as a sparse checkout sets it.
    pub(super) sparse: HashSet<Vec<u8>>,
    /// Those with assume-unchanged.
    pub(super) unwatched: HashSet<Vec<u8>>,
}

pub(super) fn flags(dir: &Path, opts: &GitOptions) -> Result<Flags, SyncError> {
    let mut flags = Flags {
        sparse: HashSet::new(),
        unwatched: HashSet::new(),
    };
    // Each is a letter, a space and the path: `S` for skip-worktree, a small letter for
    // assume-unchanged, `s` for both.
    for entry in paths(&local(&["ls-files", "-v", "-z"], dir, opts)?) {
        let Some(path) = entry.get(2..) else { continue };
        if entry[0].eq_ignore_ascii_case(&b'S') {
            flags.sparse.insert(path.to_vec());
        }
        if entry[0].is_ascii_lowercase() {
            flags.unwatched.insert(path.to_vec());
        }
    }
    Ok(flags)
}

/// The files git does not hold that stand where `changes` write one, sorted.
fn in_the_way(dir: &Path, changes: &[Change], opts: &GitOptions) -> Result<Vec<String>, SyncError> {
    let incoming = changes.iter().filter(|c| c.new.is_some());
    let incoming = Spots::new(incoming.map(|c| c.path.as_slice()));
    let own = local(&["ls-files", "-z", "--others"], dir, opts)?;
    let own: BTreeSet<String> = paths_in(&own, &incoming)
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    if !own.is_empty() {
        return Ok(own.into_iter().collect());
    }
    // Git does not list a pipe, nor see that a disk takes two spellings for one file. Where the
    // branch itself has a file that goes, or is only respelled, nothing is in the way.
    let folded = |path: &[u8]| String::from_utf8_lossy(path).to_lowercase();
    let (added, rest): (Vec<&Change>, Vec<&Change>) = changes.iter().partition(|c| c.old.is_none());
    let mine: HashSet<String> = rest.iter().map(|c| folded(&c.path)).collect();
    let mut taken = Vec::new();
    for c in added {
        if matches!(spot(dir, &c.path)?, Spot::File | Spot::Other)
            && !mine.contains(&folded(&c.path))
            && !folders_of(&c.path).any(|(_, folder)| mine.contains(&folded(folder)))
        {
            taken.push(String::from_utf8_lossy(&c.path).into_owned());
        }
    }
    // Git tells nothing of what stands at the path of a repository, and writes over it: neither my
    // own file there, nor the repository's files where a file or folder of the team takes its place.
    for c in rest {
        let goes = |entry: &Option<Entry>| entry.as_ref().is_some_and(|e| e.repository);
        if !goes(&c.old) || !incoming.meet(&c.path) {
            continue;
        }
        let lost = match spot(dir, &c.path)? {
            Spot::File | Spot::Other => true,
            Spot::Folder => !goes(&c.new) && on_disk(dir, &c.path).read_dir()?.next().is_some(),
            Spot::Missing => false,
        };
        if lost {
            taken.push(String::from_utf8_lossy(&c.path).into_owned());
        }
    }
    Ok(taken)
}

/// Those of the NUL-ended paths in `list` that meet `spots`.
fn paths_in<'a>(list: &'a [u8], spots: &'a Spots<'_>) -> impl Iterator<Item = &'a [u8]> + 'a {
    paths(list)
        // A repository inside the workspace is listed as a folder.
        .map(|p| p.strip_suffix(b"/").unwrap_or(p))
        .filter(|p| spots.meet(p))
}

/// The first few of `paths` with hidden characters escaped, and how many more there are.
pub(crate) fn few(paths: &[String]) -> String {
    first(paths, NAMED)
}

/// The first `n` of `paths` as [`few`] has them.
pub(super) fn first(paths: &[String], n: usize) -> String {
    let named: Vec<String> = paths
        .iter()
        .take(n)
        .map(|p| crate::display_key(p))
        .collect();
    match paths.len().saturating_sub(n) {
        0 => named.join(", "),
        more => format!("{} and {more} more", named.join(", ")),
    }
}
