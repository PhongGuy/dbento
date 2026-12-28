//! What of the user's own stands where a pull is about to write.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use super::commit::{local, with_paths};
use super::land::{Change, changes};
use super::shape::{Spot, folders_of, paths, pathspec_file, spot};
use super::{GitOptions, SyncError};

/// How many paths a message names before it counts the rest.
const NAMED: usize = 3;

/// Paths to look others up against: two meet when they are equal or one is a folder holding the
/// other, as a local file `x` does against an incoming `x/y`.
pub(crate) struct Spots<'a> {
    paths: HashSet<&'a [u8]>,
    folders: HashSet<&'a [u8]>,
}

impl<'a> Spots<'a> {
    pub(crate) fn new(paths: impl IntoIterator<Item = &'a [u8]>) -> Spots<'a> {
        let paths: HashSet<&[u8]> = paths.into_iter().collect();
        let folders = paths.iter().flat_map(|p| folders_of(p)).map(|(_, f)| f);
        Spots {
            folders: folders.collect(),
            paths,
        }
    }

    pub(crate) fn meet(&self, path: &[u8]) -> bool {
        self.paths.contains(path) || self.cross(path)
    }

    /// Whether `path` is a folder above one of these, or one of these a folder above it.
    pub(super) fn cross(&self, path: &[u8]) -> bool {
        self.folders.contains(path) || folders_of(path).any(|(_, f)| self.paths.contains(f))
    }
}

/// Fails with `InTheWay` or `Unsaved` when going from commit `from`, the branch's tip, to `to`
/// would touch a file git does not hold, ignored ones too, or a change not yet committed.
pub(super) fn refusal(
    dir: &Path,
    from: &str,
    to: &str,
    opts: &GitOptions,
) -> Result<(), SyncError> {
    let changes = changes(dir, from, to, opts)?;
    let paths = in_the_way(dir, &changes, opts)?;
    if !paths.is_empty() {
        return Err(SyncError::InTheWay { paths });
    }
    let changed = Spots::new(changes.iter().map(|c| c.path.as_slice()));
    let mut unsaved = BTreeSet::new();
    // On disk and in the index apart: a staged change can be undone on disk again. A pull moves a
    // submodule's commit but never its files, so those are always behind.
    for at in [
        &["diff", "--ignore-submodules=all"][..],
        &["diff", "--cached", "--ignore-submodules=none"],
    ] {
        let list = [at, &["--name-only", "--no-renames", "-z", from]].concat();
        let list = local(&list, dir, opts)?;
        unsaved.extend(paths_in(&list, &changed));
    }
    unsaved.extend(flagged(dir, from, &changes, opts)?);
    if !unsaved.is_empty() {
        return Err(SyncError::Unsaved {
            paths: unsaved.into_iter().collect(),
        });
    }
    Ok(())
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
) -> Result<Vec<String>, SyncError> {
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
    let scratch = tempfile::tempdir()?;
    let aside = &opts.aside(scratch.path().join("index"));
    let list = pathspec_file(mine)?;
    local(&with_paths(&["reset", "-q", from], &list), dir, aside)?;
    local(&["update-index", "-q", "--refresh"], dir, aside)?;
    let out = local(&["diff-files", "--name-only", "-z"], dir, aside)?;
    let mut found = Vec::new();
    for path in paths(&out) {
        if spot(dir, path)? != Spot::Missing {
            found.push(String::from_utf8_lossy(path).into_owned());
        }
    }
    Ok(found)
}

/// The paths of the index that carry a flag.
pub(super) struct Flags {
    /// Those with skip-worktree, as a sparse checkout sets it.
    pub(super) sparse: HashSet<Vec<u8>>,
    /// Those with assume-unchanged alone.
    unwatched: HashSet<Vec<u8>>,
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
        } else if entry[0].is_ascii_lowercase() {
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
    let own: BTreeSet<String> = paths_in(&own, &incoming).collect();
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
    Ok(taken)
}

/// Those of the NUL-ended paths in `list` that meet `spots`.
fn paths_in<'a>(list: &'a [u8], spots: &'a Spots<'_>) -> impl Iterator<Item = String> + 'a {
    paths(list)
        // A repository inside the workspace is listed as a folder.
        .map(|p| p.strip_suffix(b"/").unwrap_or(p))
        .filter(|p| spots.meet(p))
        .map(|p| String::from_utf8_lossy(p).into_owned())
}

/// The first few of `paths` with hidden characters escaped, and how many more there are.
pub(crate) fn few(paths: &[String]) -> String {
    let named: Vec<String> = paths
        .iter()
        .take(NAMED)
        .map(|p| crate::display_key(p))
        .collect();
    match paths.len().saturating_sub(NAMED) {
        0 => named.join(", "),
        more => format!("{} and {more} more", named.join(", ")),
    }
}
